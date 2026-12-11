use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::env;
use std::fs::canonicalize;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use saddle_cap::policy::{HostPattern, valid_launch_profile_name};
use saddle_cap::validate_unix_socket_path;
use saddle_sandbox::launch_digest;
use serde::Deserialize;

use super::sandbox_overrides::resolve_missing;
use crate::provider::CLAUDE_CODE;

const MAX_DESCRIPTION: usize = 200;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Execution {
    #[default]
    Sandbox,
    Host,
}

pub type Definitions = BTreeMap<String, Definition>;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Definition {
    executable: Option<String>,
    description: Option<String>,
    execution: Option<Execution>,
    read: Option<Vec<String>>,
    write: Option<Vec<String>>,
    read_workspace: Option<bool>,
    write_workspace: Option<bool>,
    helpers: Option<Vec<String>>,
    verify_sha256: Option<bool>,
    net: Option<Vec<String>>,
    ssh_hosts: Option<Vec<String>>,
    unix_sockets: Option<Vec<String>>,
    unix_listen: Option<Vec<String>>,
    preserve_primary_gid: Option<bool>,
    timeout_secs: Option<NonZeroU32>,
}

impl Definition {
    fn overlay(&mut self, fields: Self, source: &mut Vec<&'static str>) {
        fn replace<T>(
            target: &mut Option<T>,
            value: Option<T>,
            name: &'static str,
            source: &mut Vec<&'static str>,
        ) {
            if value.is_some() {
                *target = value;
                source.push(name);
            }
        }

        replace(&mut self.execution, fields.execution, "execution", source);
        replace(
            &mut self.description,
            fields.description,
            "description",
            source,
        );
        replace(&mut self.read, fields.read, "read", source);
        replace(&mut self.write, fields.write, "write", source);
        replace(
            &mut self.read_workspace,
            fields.read_workspace,
            "read-workspace",
            source,
        );
        replace(
            &mut self.write_workspace,
            fields.write_workspace,
            "write-workspace",
            source,
        );
        replace(&mut self.helpers, fields.helpers, "helpers", source);
        replace(
            &mut self.verify_sha256,
            fields.verify_sha256,
            "verify-sha256",
            source,
        );
        replace(&mut self.net, fields.net, "net", source);
        replace(&mut self.ssh_hosts, fields.ssh_hosts, "ssh-hosts", source);
        replace(
            &mut self.unix_sockets,
            fields.unix_sockets,
            "unix-sockets",
            source,
        );
        replace(
            &mut self.unix_listen,
            fields.unix_listen,
            "unix-listen",
            source,
        );
        replace(
            &mut self.preserve_primary_gid,
            fields.preserve_primary_gid,
            "preserve-primary-gid",
            source,
        );
        replace(
            &mut self.timeout_secs,
            fields.timeout_secs,
            "timeout-secs",
            source,
        );
    }
}

#[derive(Clone, Debug)]
pub struct Resolved {
    pub executable: PathBuf,
    pub description: Option<String>,
    pub host_execution: bool,
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub read_workspace: bool,
    pub write_workspace: bool,
    pub helpers: Vec<PathBuf>,
    pub verify_sha256: bool,
    pub net: Vec<String>,
    pub ssh_hosts: Vec<String>,
    pub unix_sockets: Vec<String>,
    pub unix_listen: Vec<PathBuf>,
    pub preserve_primary_gid: bool,
    pub timeout_secs: Option<NonZeroU32>,
    pub workspace_fields: Vec<&'static str>,
}

pub fn validate_global(definitions: &Definitions) -> Result<()> {
    for (name, definition) in definitions {
        validate(name, definition)?;
        if definition.executable.is_none() {
            bail!("launch-profiles.{name} needs an executable");
        }
        if name == CLAUDE_CODE {
            if definition.execution != Some(Execution::Host) {
                bail!("launch-profiles.{name} requires host execution");
            }
            validate_host(name, definition)?;
        }
    }
    Ok(())
}

pub fn resolve(
    mut base: Definitions,
    overlay: Definitions,
    protected: &[PathBuf],
) -> Result<BTreeMap<String, Resolved>> {
    let mut workspace_fields = BTreeMap::new();
    for (name, mut fields) in overlay {
        if name == CLAUDE_CODE {
            bail!("launch-profiles.{name} is reserved for protected user configuration");
        }
        validate(&name, &fields)?;
        let mut source = Vec::new();
        let inherited = match base.entry(name.clone()) {
            Entry::Occupied(entry) => {
                if fields.executable.is_some() {
                    bail!(
                        "launch-profiles.{name} inherits its executable; use a new profile name to select an executable"
                    );
                }
                entry.into_mut()
            }
            Entry::Vacant(entry) => {
                source.push("executable");
                entry.insert(Definition {
                    executable: fields.executable.take(),
                    ..Definition::default()
                })
            }
        };
        inherited.overlay(fields, &mut source);
        workspace_fields.insert(name, source);
    }
    base.into_iter()
        .map(|(name, definition)| {
            let host_execution = definition.execution == Some(Execution::Host);
            if host_execution {
                validate_host(&name, &definition)?;
            }
            let executable = definition
                .executable
                .with_context(|| format!("launch-profiles.{name} needs an executable"))?;
            let executable = check_path(&executable, protected)
                .with_context(|| format!("launch-profiles.{name}.executable"))?;
            let read = definition
                .read
                .unwrap_or_default()
                .iter()
                .map(|path| check_path(path, protected))
                .collect::<Result<_>>()
                .with_context(|| format!("launch-profiles.{name}.read"))?;
            let write = definition
                .write
                .unwrap_or_default()
                .iter()
                .map(|path| check_path(path, protected))
                .collect::<Result<_>>()
                .with_context(|| format!("launch-profiles.{name}.write"))?;
            let helpers = definition
                .helpers
                .unwrap_or_default()
                .iter()
                .map(|path| check_path(path, protected))
                .collect::<Result<_>>()
                .with_context(|| format!("launch-profiles.{name}.helpers"))?;
            let unix_listen: Vec<_> = definition.unix_listen.iter().flatten()
                .map(|path| check_path(path, protected))
                .collect::<Result<_>>()
                .with_context(|| format!("launch-profiles.{name}.unix-listen"))?;
            if !unix_listen.is_empty()
                && [&definition.net, &definition.ssh_hosts, &definition.unix_sockets]
                    .into_iter().flatten().any(|list| !list.is_empty())
            {
                bail!("launch-profiles.{name}.unix-listen cannot be combined with outbound network or socket lists");
            }
            let preserve_primary_gid = definition.preserve_primary_gid.unwrap_or_default();
            if preserve_primary_gid && unix_listen.is_empty() {
                bail!("launch-profiles.{name}.preserve-primary-gid requires a nonempty unix-listen list");
            }
            let workspace_fields = workspace_fields.remove(&name).unwrap_or_default();
            Ok((
                name,
                Resolved {
                    executable,
                    description: definition
                        .description
                        .map(|description| description.trim().to_owned()),
                    host_execution,
                    read,
                    write,
                    read_workspace: definition.read_workspace.unwrap_or(!host_execution),
                    write_workspace: definition.write_workspace.unwrap_or(!host_execution),
                    helpers,
                    verify_sha256: definition.verify_sha256.unwrap_or(false),
                    net: definition
                        .net
                        .unwrap_or_default()
                        .into_iter()
                        .map(|host| host.to_ascii_lowercase())
                        .collect(),
                    ssh_hosts: definition.ssh_hosts.unwrap_or_default(),
                    unix_sockets: definition.unix_sockets.unwrap_or_default(),
                    unix_listen,
                    preserve_primary_gid,
                    timeout_secs: definition.timeout_secs,
                    workspace_fields,
                },
            ))
        })
        .collect()
}

fn validate_host(name: &str, definition: &Definition) -> Result<()> {
    let sandbox_lists = [
        &definition.read,
        &definition.write,
        &definition.helpers,
        &definition.net,
        &definition.ssh_hosts,
        &definition.unix_sockets,
        &definition.unix_listen,
    ]
    .into_iter()
    .flatten()
    .any(|list| !list.is_empty());
    let sandbox_flags = [
        definition.read_workspace,
        definition.write_workspace,
        definition.preserve_primary_gid,
    ]
    .into_iter()
    .flatten()
    .any(|enabled| enabled);
    if sandbox_lists || sandbox_flags {
        bail!("launch-profiles.{name}.execution = 'host' cannot use sandbox claims or helpers");
    }
    Ok(())
}

fn validate(name: &str, fields: &Definition) -> Result<()> {
    if !valid_launch_profile_name(name) {
        bail!("invalid launch profile name {name:?}: use 1-64 letters, digits, `-` or `_`");
    }
    if let Some(description) = &fields.description {
        validate_description(name, description)?;
    }
    for host in fields.net.iter().flatten() {
        if !matches!(HostPattern::parse(host), Ok(HostPattern::Exact(_))) {
            bail!(
                "launch-profiles.{name}.net needs an exact hostname or IP for HTTPS on port 443, got {host:?}"
            );
        }
    }
    for host in fields.ssh_hosts.iter().flatten() {
        if !matches!(HostPattern::parse(host), Ok(HostPattern::Exact(_))) {
            bail!(
                "launch-profiles.{name}.ssh-hosts needs an exact hostname or IP for SSH on port 22, got {host:?}"
            );
        }
    }
    for path in fields.unix_sockets.iter().flatten() {
        if validate_unix_socket_path(path).is_err() {
            bail!(
                "launch-profiles.{name}.unix-sockets needs an exact absolute socket path, got {path:?}"
            );
        }
    }
    for path in fields
        .executable
        .iter()
        .chain(fields.read.iter().flatten())
        .chain(fields.write.iter().flatten())
        .chain(fields.helpers.iter().flatten())
        .chain(fields.unix_listen.iter().flatten())
    {
        expand(path).with_context(|| format!("launch-profiles.{name}"))?;
    }
    Ok(())
}

fn validate_description(name: &str, description: &str) -> Result<()> {
    let description = description.trim();
    if description.is_empty() {
        bail!("launch-profiles.{name}.description must not be empty");
    }
    if description.chars().count() > MAX_DESCRIPTION {
        bail!("launch-profiles.{name}.description is longer than {MAX_DESCRIPTION} characters");
    }
    if description.chars().any(char::is_control) {
        bail!("launch-profiles.{name}.description must be one line without control characters");
    }
    Ok(())
}

fn expand(written: &str) -> Result<PathBuf> {
    let path = match written.strip_prefix("~/") {
        Some(rest) => PathBuf::from(env::var_os("HOME").context("`~/` needs HOME to be set")?)
            .join(rest.trim_start_matches('/')),
        None => PathBuf::from(written),
    };
    if !path.is_absolute()
        || written.contains('\0')
        || path.components().any(|c| c == Component::ParentDir)
    {
        bail!("expected an absolute path or ~/path without `..`, got {written:?}");
    }
    Ok(path)
}

fn check_path(written: &str, protected: &[PathBuf]) -> Result<PathBuf> {
    let path = expand(written)?;
    let resolved = resolve_missing(&path)?;
    for directory in protected {
        let actual = resolve_missing(directory)?;
        for candidate in [&path, &resolved] {
            if candidate.starts_with(directory)
                || directory.starts_with(candidate)
                || candidate.starts_with(&actual)
                || actual.starts_with(candidate)
            {
                bail!("launch profile path {written:?} overlaps protected config/state");
            }
        }
    }
    Ok(path)
}

#[derive(Clone, Default)]
pub struct Baselines {
    digests: BTreeMap<PathBuf, Result<[u8; 32], String>>,
    claude_targets: BTreeMap<PathBuf, Result<PathBuf, String>>,
}

impl Baselines {
    pub fn enroll(&mut self, profiles: &BTreeMap<String, Resolved>) {
        for (name, profile) in profiles {
            let executable = if name == CLAUDE_CODE {
                let target = self
                    .claude_targets
                    .entry(profile.executable.clone())
                    .or_insert_with(|| {
                        canonicalize(&profile.executable).map_err(|error| error.to_string())
                    });
                let Ok(target) = target else {
                    continue;
                };
                target
            } else {
                &profile.executable
            };
            if !profile.verify_sha256 {
                continue;
            }
            for path in [executable].into_iter().chain(&profile.helpers) {
                self.digests
                    .entry(path.clone())
                    .or_insert_with(|| launch_digest(path).map_err(|error| error.to_string()));
            }
        }
    }

    pub fn claude_target(&self, configured: &Path) -> Result<&Path> {
        match self.claude_targets.get(configured) {
            Some(Ok(target)) => Ok(target),
            Some(Err(why)) => bail!(
                "cannot resolve claude code executable {}: {why}; restart Saddle after checking the path",
                configured.display()
            ),
            None => bail!(
                "claude code executable was not resolved; restart Saddle after checking the path"
            ),
        }
    }

    pub fn expected(&self, profile: &Resolved, path: &Path) -> Result<Option<[u8; 32]>, String> {
        if !profile.verify_sha256 {
            return Ok(None);
        }
        match self.digests.get(path) {
            Some(Ok(digest)) => Ok(Some(*digest)),
            result => {
                let why = match result {
                    Some(Err(why)) => why.as_str(),
                    _ => "baseline not recorded",
                };
                Err(format!(
                    "cannot verify launch binary {}: {why}; restart Saddle after checking the path",
                    path.display()
                ))
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Baselines, MAX_DESCRIPTION, resolve};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::slice::from_ref;
    use tempfile::tempdir;

    #[test]
    fn a_description_inherits_and_the_workspace_may_replace_it() {
        let temp = tempdir().unwrap();
        let executable = temp.path().join("program");
        let base =
            format!("[demo]\nexecutable = {executable:?}\ndescription = '  the demo tool  '\n");
        let profiles = |overlay: &str| {
            resolve(
                toml::from_str(&base).unwrap(),
                toml::from_str(overlay).unwrap(),
                &[],
            )
            .unwrap()
        };
        let inherited = profiles("[demo]\ntimeout-secs = 5\n");
        assert_eq!(
            inherited["demo"].description.as_deref(),
            Some("the demo tool")
        );
        assert_eq!(inherited["demo"].workspace_fields, ["timeout-secs"]);
        let replaced = profiles("[demo]\ndescription = 'this directory only'\n");
        assert_eq!(
            replaced["demo"].description.as_deref(),
            Some("this directory only")
        );
        assert_eq!(replaced["demo"].workspace_fields, ["description"]);
    }

    #[test]
    fn a_description_is_one_short_line_of_text() {
        let temp = tempdir().unwrap();
        let executable = temp.path().join("program");
        let base = format!("[demo]\nexecutable = {executable:?}\n");
        let resolve_with = |written: &str| {
            resolve(
                toml::from_str(&base).unwrap(),
                toml::from_str(&format!("[demo]\ndescription = {written}\n")).unwrap(),
                &[],
            )
        };
        for (written, expected) in [
            (r#""""#, "must not be empty"),
            (r#""   ""#, "must not be empty"),
            (r#""one\ntwo""#, "one line without control characters"),
            (r#""one\ttwo""#, "one line without control characters"),
        ] {
            let error = resolve_with(written).unwrap_err().to_string();
            assert!(error.contains(expected), "{written}: {error}");
        }
        let long = "x".repeat(MAX_DESCRIPTION + 1);
        let error = resolve_with(&format!("\"{long}\""))
            .unwrap_err()
            .to_string();
        assert!(error.contains("longer than 200 characters"), "{error}");
        let exact = "x".repeat(MAX_DESCRIPTION);
        assert_eq!(
            resolve_with(&format!("\"{exact}\"")).unwrap()["demo"]
                .description
                .as_deref(),
            Some(exact.as_str())
        );
    }

    #[test]
    fn workspace_fields_include_explicit_false_and_empty_replacements() {
        let temp = tempdir().unwrap();
        let executable = temp.path().join("program");
        let base = format!(
            "[inherited]\nexecutable = {executable:?}\nread-workspace = true\nnet = ['example.com']"
        );
        let overlay = format!(
            "[inherited]\nnet = []\nread-workspace = false\n[local]\nnet = []\nexecutable = {executable:?}\nread-workspace = false"
        );
        let profiles = resolve(
            toml::from_str(&base).unwrap(),
            toml::from_str(&overlay).unwrap(),
            &[],
        )
        .unwrap();
        let inherited = &profiles["inherited"];
        assert_eq!(inherited.workspace_fields, ["read-workspace", "net"]);
        assert_eq!(inherited.executable, executable);
        assert!(!inherited.read_workspace);
        assert!(inherited.net.is_empty());
        let local = &profiles["local"];
        assert_eq!(
            local.workspace_fields,
            ["executable", "read-workspace", "net"]
        );
        assert_eq!(local.executable, executable);
        assert!(!local.read_workspace);
        assert!(local.net.is_empty());
    }

    #[test]
    fn claude_code_rejects_workspace_launch_profiles_and_overrides() {
        let base = "[claude-code]\nexecution = 'host'\nexecutable = '/usr/bin/claude'\n";
        for (global, workspace) in [("", base), (base, "[claude-code]\ntimeout-secs = 30\n")] {
            let error = resolve(
                toml::from_str(global).unwrap(),
                toml::from_str(workspace).unwrap(),
                &[],
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("reserved for protected user configuration"),
                "{error}"
            );
        }
    }

    #[test]
    fn claude_code_symlink_target_and_digest_survive_reload() {
        let dir = tempdir().unwrap();
        let alias = dir.path().join("claude");
        let first = dir.path().join("v1");
        let second = dir.path().join("v2");
        fs::write(&first, b"\x7fELF-first").unwrap();
        fs::write(&second, b"\x7fELF-second").unwrap();
        symlink("v1", &alias).unwrap();
        let base = format!(
            "[claude-code]\nexecution = 'host'\nexecutable = {alias:?}\nverify-sha256 = true"
        );
        let profiles = || resolve(toml::from_str(&base).unwrap(), Default::default(), &[]).unwrap();
        let mut baselines = Baselines::default();
        baselines.enroll(&profiles());
        let first_target = baselines.claude_target(&alias).unwrap().to_owned();
        assert_eq!(first_target, fs::canonicalize(first).unwrap());
        let original = baselines
            .expected(&profiles()["claude-code"], &first_target)
            .unwrap();
        assert!(original.is_some());
        fs::remove_file(&alias).unwrap();
        symlink("v2", &alias).unwrap();
        baselines.enroll(&profiles());
        assert_eq!(baselines.claude_target(&alias).unwrap(), first_target);
        assert_eq!(
            baselines
                .expected(&profiles()["claude-code"], &first_target)
                .unwrap(),
            original
        );
        let mut restarted = Baselines::default();
        restarted.enroll(&profiles());
        let target = restarted.claude_target(&alias).unwrap();
        assert_eq!(target, fs::canonicalize(second).unwrap());
        assert_ne!(
            restarted
                .expected(&profiles()["claude-code"], target)
                .unwrap(),
            original
        );
    }

    #[test]
    fn listener_directories_layer_and_cannot_combine_with_outbound_access() {
        let dir = tempdir().unwrap();
        let listen = dir.path().join("listen");
        let other = dir.path().join("other");
        let base =
            format!("[server]\nexecutable = '/usr/bin/server'\nunix-listen = [{listen:?}]\n");
        let resolve_with = |overlay: &str, protected: &[PathBuf]| {
            resolve(
                toml::from_str(&base).unwrap(),
                toml::from_str(overlay).unwrap(),
                protected,
            )
        };
        assert_eq!(
            resolve_with("", &[]).unwrap()["server"]
                .unix_listen
                .as_slice(),
            from_ref(&listen)
        );
        let changed = resolve_with(&format!("[server]\nunix-listen = [{other:?}]"), &[]).unwrap();
        assert_eq!(changed["server"].unix_listen, [other]);
        assert_eq!(changed["server"].workspace_fields, ["unix-listen"]);
        let cleared = resolve_with("[server]\nunix-listen = []", &[]).unwrap();
        assert!(cleared["server"].unix_listen.is_empty());
        assert!(!resolve_with("", &[]).unwrap()["server"].preserve_primary_gid);
        let preserve = resolve_with("[server]\npreserve-primary-gid = true", &[]).unwrap();
        assert!(preserve["server"].preserve_primary_gid);
        assert_eq!(
            preserve["server"].workspace_fields,
            ["preserve-primary-gid"]
        );
        let error = resolve_with(
            "[server]\nunix-listen = []\npreserve-primary-gid = true",
            &[],
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires a nonempty unix-listen list")
        );
        for conflict in [
            "net = ['example.org']",
            "ssh-hosts = ['example.org']",
            "unix-sockets = ['/run/host.sock']",
        ] {
            let error = resolve_with(&format!("[server]\n{conflict}"), &[]).unwrap_err();
            assert!(
                error.to_string().contains("cannot be combined"),
                "{error:#}"
            );
        }
        let error = resolve_with("", &[listen]).unwrap_err();
        assert!(format!("{error:#}").contains("overlaps protected config/state"));
    }

    #[test]
    fn launch_digest_baselines_are_opt_in_and_survive_reload() {
        let dir = tempdir().unwrap();
        let executable = dir.path().join("binary");
        fs::write(&executable, b"\x7fELF-original").unwrap();
        let base = format!("[demo]\nexecutable = {:?}\n", executable.to_str().unwrap());
        let profiles = |overlay: &str| {
            resolve(
                toml::from_str(&base).unwrap(),
                toml::from_str(overlay).unwrap(),
                &[],
            )
            .unwrap()
        };
        let mut baselines = Baselines::default();
        let disabled = profiles("");
        baselines.enroll(&disabled);
        assert_eq!(
            baselines.expected(&disabled["demo"], &executable).unwrap(),
            None
        );
        let enabled = profiles("[demo]\nverify-sha256 = true\n");
        assert_eq!(enabled["demo"].workspace_fields, ["verify-sha256"]);
        baselines.enroll(&enabled);
        let original = baselines.expected(&enabled["demo"], &executable).unwrap();
        assert!(original.is_some());
        fs::write(&executable, b"\x7fELF-modified").unwrap();
        baselines.enroll(&profiles("[demo]\nverify-sha256 = false\n"));
        baselines.enroll(&enabled);
        assert_eq!(
            baselines.expected(&enabled["demo"], &executable).unwrap(),
            original
        );
        let mut restarted = Baselines::default();
        restarted.enroll(&enabled);
        assert_ne!(
            restarted.expected(&enabled["demo"], &executable).unwrap(),
            original
        );
    }

    #[test]
    fn a_cloned_baseline_keeps_the_original_digest_for_the_same_path() {
        let temp = tempdir().unwrap();
        let executable = temp.path().join("program");
        fs::copy("/bin/true", &executable).unwrap();
        let base = format!("[demo]\nexecutable = {executable:?}\nverify-sha256 = true\n");
        let profiles = resolve(
            toml::from_str(&base).unwrap(),
            toml::from_str("").unwrap(),
            &[],
        )
        .unwrap();
        let profile = &profiles["demo"];
        let mut original = Baselines::default();
        original.enroll(&profiles);
        let mut cloned = original.clone();
        fs::copy("/bin/false", &executable).unwrap();
        cloned.enroll(&profiles);
        let mut fresh = Baselines::default();
        fresh.enroll(&profiles);
        assert_eq!(
            cloned.expected(profile, &executable),
            original.expected(profile, &executable)
        );
        assert_ne!(
            fresh.expected(profile, &executable),
            original.expected(profile, &executable)
        );
    }

    #[test]
    fn write_paths_resolve_inherit_and_refuse_protected_directories() {
        let dir = tempdir().unwrap();
        let executable = dir.path().join("binary");
        fs::write(&executable, b"\x7fELF").unwrap();
        let cache = dir.path().join("cache");
        let other = dir.path().join("other");
        let state = dir.path().join("state");
        for path in [&cache, &other, &state] {
            fs::create_dir_all(path).unwrap();
        }
        let base = format!(
            "[demo]\nexecutable = {:?}\nwrite = [{:?}]\n",
            executable.to_str().unwrap(),
            cache.to_str().unwrap()
        );
        let profiles = |overlay: &str| {
            resolve(
                toml::from_str(&base).unwrap(),
                toml::from_str(overlay).unwrap(),
                &[],
            )
            .unwrap()
        };
        assert_eq!(from_ref(&cache), profiles("")["demo"].write.as_slice());
        let replaced = profiles(&format!(
            "[demo]\nwrite = [{:?}]\n",
            other.to_str().unwrap()
        ));
        assert_eq!(from_ref(&other), replaced["demo"].write.as_slice());
        assert_eq!(replaced["demo"].workspace_fields, ["write"]);
        assert!(profiles("[demo]\nwrite = []\n")["demo"].write.is_empty());

        let protected = format!(
            "[demo]\nexecutable = {:?}\nwrite = [{:?}]\n",
            executable.to_str().unwrap(),
            state.to_str().unwrap()
        );
        let refused = format!(
            "{:#}",
            resolve(
                toml::from_str(&protected).unwrap(),
                Default::default(),
                from_ref(&state),
            )
            .unwrap_err()
        );
        assert!(refused.contains("launch-profiles.demo.write"), "{refused}");
        assert!(
            refused.contains("overlaps protected config/state"),
            "{refused}"
        );
    }
}
