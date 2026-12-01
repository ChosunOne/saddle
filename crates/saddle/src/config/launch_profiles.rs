use std::collections::BTreeMap;
use std::env;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use saddle_cap::policy::{HostPattern, valid_launch_profile_name};
use saddle_cap::validate_unix_socket_path;
use saddle_sandbox::launch_digest;
use serde::Deserialize;

use super::sandbox_overrides::resolve_missing;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum ListenerIdentity {
    #[default]
    Namespaced,
    Host,
}

pub type Definitions = BTreeMap<String, Definition>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Definition {
    executable: Option<String>,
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
    unix_listen_identity: Option<ListenerIdentity>,
    unix_listen_directory_group: Option<u32>,
    timeout_secs: Option<NonZeroU32>,
}

#[derive(Debug)]
pub struct Resolved {
    pub executable: PathBuf,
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
    pub unix_listen_host_gid: Option<u32>,
    pub timeout_secs: Option<NonZeroU32>,
    pub workspace_fields: Vec<&'static str>,
}

pub fn validate_global(definitions: &Definitions) -> Result<()> {
    for (name, definition) in definitions {
        validate(name, definition)?;
        if definition.executable.is_none() {
            bail!("launch-profiles.{name} needs an executable");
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
    for (name, fields) in overlay {
        validate(&name, &fields)?;
        let mut source = Vec::new();
        if let Some(inherited) = base.get_mut(&name) {
            if fields.executable.is_some() {
                bail!(
                    "launch-profiles.{name} inherits its executable; use a new profile name to select an executable"
                );
            }
            if let Some(read) = fields.read {
                inherited.read = Some(read);
                source.push("read");
            }
            if let Some(write) = fields.write {
                inherited.write = Some(write);
                source.push("write");
            }
            for (value, name) in [
                (fields.read_workspace, "read-workspace"),
                (fields.write_workspace, "write-workspace"),
            ] {
                if let Some(value) = value {
                    let target = if name == "read-workspace" {
                        &mut inherited.read_workspace
                    } else {
                        &mut inherited.write_workspace
                    };
                    *target = Some(value);
                    source.push(name);
                }
            }
            if let Some(helpers) = fields.helpers {
                inherited.helpers = Some(helpers);
                source.push("helpers");
            }
            if let Some(verify) = fields.verify_sha256 {
                inherited.verify_sha256 = Some(verify);
                source.push("verify-sha256");
            }
            if let Some(net) = fields.net {
                inherited.net = Some(net);
                source.push("net");
            }
            if let Some(hosts) = fields.ssh_hosts {
                inherited.ssh_hosts = Some(hosts);
                source.push("ssh-hosts");
            }
            if let Some(sockets) = fields.unix_sockets {
                inherited.unix_sockets = Some(sockets);
                source.push("unix-sockets");
            }
            if let Some(dirs) = fields.unix_listen {
                inherited.unix_listen = Some(dirs);
                source.push("unix-listen");
            }
            if let Some(preserve) = fields.preserve_primary_gid {
                inherited.preserve_primary_gid = Some(preserve);
                source.push("preserve-primary-gid");
            }
            if let Some(identity) = fields.unix_listen_identity {
                inherited.unix_listen_identity = Some(identity);
                if identity == ListenerIdentity::Namespaced {
                    inherited.unix_listen_directory_group = None;
                }
                source.push("unix-listen-identity");
            }
            if let Some(gid) = fields.unix_listen_directory_group {
                inherited.unix_listen_directory_group = Some(gid);
                source.push("unix-listen-directory-group");
            }
            if let Some(timeout) = fields.timeout_secs {
                inherited.timeout_secs = Some(timeout);
                source.push("timeout-secs");
            }
        } else {
            source.push("executable");
            if fields.read.is_some() {
                source.push("read");
            }
            if fields.write.is_some() {
                source.push("write");
            }
            if fields.read_workspace.is_some() {
                source.push("read-workspace");
            }
            if fields.write_workspace.is_some() {
                source.push("write-workspace");
            }
            if fields.helpers.is_some() {
                source.push("helpers");
            }
            if fields.verify_sha256.is_some() {
                source.push("verify-sha256");
            }
            if fields.net.is_some() {
                source.push("net");
            }
            if fields.ssh_hosts.is_some() {
                source.push("ssh-hosts");
            }
            if fields.unix_sockets.is_some() {
                source.push("unix-sockets");
            }
            if fields.unix_listen.is_some() {
                source.push("unix-listen");
            }
            if fields.preserve_primary_gid.is_some() {
                source.push("preserve-primary-gid");
            }
            if fields.unix_listen_identity.is_some() {
                source.push("unix-listen-identity");
            }
            if fields.unix_listen_directory_group.is_some() {
                source.push("unix-listen-directory-group");
            }
            if fields.timeout_secs.is_some() {
                source.push("timeout-secs");
            }
            base.insert(name.clone(), fields);
        }
        workspace_fields.insert(name, source);
    }
    base.into_iter()
        .map(|(name, definition)| {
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
            let unix_listen_host_gid = if definition.unix_listen_identity == Some(ListenerIdentity::Host) {
                if unix_listen.len() != 1 || preserve_primary_gid {
                    bail!("launch-profiles.{name}.unix-listen-identity = 'host' requires one listener directory and cannot preserve-primary-gid");
                }
                Some(definition.unix_listen_directory_group.filter(|gid| *gid != u32::MAX)
                    .with_context(|| format!("launch-profiles.{name}.unix-listen-directory-group needs a numeric host GID"))?)
            } else {
                if definition.unix_listen_directory_group.is_some() {
                    bail!("launch-profiles.{name}.unix-listen-directory-group requires unix-listen-identity = 'host'");
                }
                None
            };
            let workspace_fields = workspace_fields.remove(&name).unwrap_or_default();
            Ok((
                name,
                Resolved {
                    executable,
                    read,
                    write,
                    read_workspace: definition.read_workspace.unwrap_or(true),
                    write_workspace: definition.write_workspace.unwrap_or(true),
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
                    unix_listen_host_gid,
                    timeout_secs: definition.timeout_secs,
                    workspace_fields,
                },
            ))
        })
        .collect()
}

fn validate(name: &str, fields: &Definition) -> Result<()> {
    if !valid_launch_profile_name(name) {
        bail!("invalid launch profile name {name:?}: use 1-64 letters, digits, `-` or `_`");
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

#[derive(Default)]
pub struct Baselines(BTreeMap<PathBuf, Result<[u8; 32], String>>);

impl Baselines {
    pub fn enroll(&mut self, profiles: &BTreeMap<String, Resolved>) {
        for profile in profiles.values().filter(|profile| profile.verify_sha256) {
            for path in [&profile.executable].into_iter().chain(&profile.helpers) {
                self.0
                    .entry(path.clone())
                    .or_insert_with(|| launch_digest(path).map_err(|error| error.to_string()));
            }
        }
    }

    pub fn expected(&self, profile: &Resolved, path: &Path) -> Result<Option<[u8; 32]>, String> {
        if !profile.verify_sha256 {
            return Ok(None);
        }
        match self.0.get(path) {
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
    use super::{Baselines, resolve};
    use std::fs;
    use std::path::PathBuf;
    use std::slice::from_ref;
    use tempfile::tempdir;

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
    fn host_listeners_require_one_directory_and_an_explicit_gid() {
        let base = "[server]\nexecutable = '/usr/bin/server'\nunix-listen = ['/run/server']\n";
        let host = "unix-listen-identity = 'host'\nunix-listen-directory-group = 941\n";
        let resolve_with = |base: &str, overlay: &str| {
            resolve(
                toml::from_str(base).unwrap(),
                toml::from_str(overlay).unwrap(),
                &[],
            )
        };
        assert_eq!(
            resolve_with(&format!("{base}{host}"), "").unwrap()["server"].unix_listen_host_gid,
            Some(941)
        );
        assert_eq!(
            resolve_with(
                &format!("{base}{host}"),
                "[server]\nunix-listen-identity = 'namespaced'"
            )
            .unwrap()["server"]
                .unix_listen_host_gid,
            None
        );
        for invalid in [
            "unix-listen-directory-group = 941",
            "unix-listen-identity = 'host'",
            "unix-listen-identity = 'host'\nunix-listen-directory-group = 4294967295",
            "unix-listen-identity = 'host'\nunix-listen-directory-group = 941\npreserve-primary-gid = true",
        ] {
            assert!(
                resolve_with(&format!("{base}{invalid}"), "").is_err(),
                "{invalid}"
            );
        }
        assert!(resolve_with(&format!("{base}{host}"), "[server]\nunix-listen = []").is_err());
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
