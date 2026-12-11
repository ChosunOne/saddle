use std::collections::BTreeSet;

use crate::policy::{FsGrant, Grants, HostPattern, McpReach, NetGrant, RuleId};
use crate::roots::RootName;

pub fn narrow(agent: &Grants, reach: &McpReach, what: &str) -> Result<Grants, String> {
    let mut out = Grants {
        exec: agent.exec.clone(),
        ..Grants::default()
    };
    out.fs_read = narrow_fs(&agent.fs_read, &reach.fs_read, what, "read")?;
    out.fs_write = narrow_fs(&agent.fs_write, &reach.fs_write, what, "write")?;
    out.net = narrow_net(&agent.net, &reach.net, what)?;
    Ok(out)
}

fn narrow_fs(
    agent: &[FsGrant],
    asked: &[FsGrant],
    what: &str,
    verb: &str,
) -> Result<Vec<FsGrant>, String> {
    if asked.is_empty() {
        return Ok(agent.to_vec());
    }
    let mut out = Vec::new();
    for want in asked {
        let mut held = agent.iter().filter(|g| g.root == want.root).peekable();
        if held.peek().is_none() {
            return Err(format!(
                "{what} asks to {verb} root `{}`, which the agent does not hold",
                want.root
            ));
        }
        out.push(want.with_parent_exclusions(held.flat_map(|grant| &grant.exclude))?);
    }
    Ok(out)
}

fn narrow_net(agent: &[NetGrant], asked: &[NetGrant], what: &str) -> Result<Vec<NetGrant>, String> {
    if asked.is_empty() {
        return Ok(agent.to_vec());
    }
    let mut out = Vec::new();
    for want in asked {
        let covered = agent.iter().find(|g| covers(g, want));
        if covered.is_none() {
            return Err(format!(
                "{what} asks to reach {}, which the agent's net grants do not cover",
                describe_net(want)
            ));
        }
        out.push(want.clone());
    }
    Ok(out)
}

pub(crate) fn covers(outer: &NetGrant, inner: &NetGrant) -> bool {
    outer.scheme == inner.scheme
        && outer.port.unwrap_or(outer.scheme.default_port())
            == inner.port.unwrap_or(inner.scheme.default_port())
        && covers_host(&outer.host, &inner.host)
}

fn covers_host(outer: &HostPattern, inner: &HostPattern) -> bool {
    match (outer, inner) {
        (HostPattern::Any, _) => true,
        (HostPattern::Exact(a), HostPattern::Exact(b)) => a.eq_ignore_ascii_case(b),
        (HostPattern::Exact(_), _) => false,
        (HostPattern::Suffix(suffix), HostPattern::Suffix(inner)) => {
            suffix.eq_ignore_ascii_case(inner) || is_subdomain(inner, suffix)
        }
        (HostPattern::Suffix(suffix), HostPattern::Exact(host)) => is_subdomain(host, suffix),
        (HostPattern::Suffix(_), HostPattern::Any) => false,
    }
}

fn is_subdomain(host: &str, suffix: &str) -> bool {
    host.strip_suffix(suffix)
        .is_some_and(|head| head.ends_with('.'))
}

fn describe_net(grant: &NetGrant) -> String {
    format!(
        "{}://{}:{}",
        grant.scheme.as_str(),
        grant.host,
        grant.port.unwrap_or(grant.scheme.default_port())
    )
}

pub fn roots_of(grants: &Grants) -> BTreeSet<RootName> {
    grants
        .fs_read
        .iter()
        .chain(&grants.fs_write)
        .map(|g| g.root.clone())
        .collect()
}

pub fn rules_of(grants: &Grants) -> Vec<&RuleId> {
    let files = grants
        .fs_read
        .iter()
        .chain(&grants.fs_write)
        .map(|g| &g.rule);
    let hosts = grants.net.iter().map(|g| &g.rule);
    let sockets = grants.unix_sockets.iter().map(|g| &g.rule);
    files.chain(hosts).chain(sockets).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Principal;
    use crate::policy::{Policy, UrlScheme};
    use crate::roots::{RelPath, Roots};
    use proptest::prelude::*;
    use proptest::strategy::Strategy;
    use std::fs;
    use std::path::Path;

    fn host_label() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "a", "b", "api", "example", "test", "x-1", "0", "node2",
        ])
        .prop_map(str::to_owned)
    }

    fn host_name() -> impl Strategy<Value = String> {
        prop::collection::vec(host_label(), 1..=4).prop_map(|labels| labels.join("."))
    }

    fn host_pattern() -> impl Strategy<Value = HostPattern> {
        prop_oneof![
            host_name().prop_map(|host| HostPattern::parse(&host).unwrap()),
            host_name().prop_map(|suffix| HostPattern::parse(&format!("*.{suffix}")).unwrap()),
            Just(HostPattern::Any),
        ]
    }

    fn covering_host_patterns() -> impl Strategy<Value = (HostPattern, HostPattern)> {
        prop_oneof![
            host_pattern().prop_map(|inner| (HostPattern::Any, inner)),
            host_name().prop_map(|host| {
                let pattern = HostPattern::parse(&host).unwrap();
                (pattern.clone(), pattern)
            }),
            host_name().prop_map(|suffix| {
                let pattern = HostPattern::parse(&format!("*.{suffix}")).unwrap();
                (pattern.clone(), pattern)
            }),
            (host_name(), host_label()).prop_map(|(suffix, child)| {
                (
                    HostPattern::parse(&format!("*.{suffix}")).unwrap(),
                    HostPattern::parse(&format!("{child}.{suffix}")).unwrap(),
                )
            }),
            (host_name(), host_label(), host_label()).prop_map(|(suffix, child, grandchild)| {
                (
                    HostPattern::parse(&format!("*.{suffix}")).unwrap(),
                    HostPattern::parse(&format!("*.{grandchild}.{child}.{suffix}")).unwrap(),
                )
            },),
        ]
    }

    fn matching_host(pattern: &HostPattern) -> BoxedStrategy<String> {
        match pattern {
            HostPattern::Any => host_name().boxed(),
            HostPattern::Exact(host) => {
                let host = host.clone();
                prop_oneof![Just(host.clone()), Just(host.to_ascii_uppercase())].boxed()
            }
            HostPattern::Suffix(suffix) => {
                let suffix = suffix.clone();
                (host_label(), host_label(), prop::bool::ANY)
                    .prop_map(move |(child, grandchild, upper)| {
                        let host = format!("{grandchild}.{child}.{suffix}");
                        if upper {
                            host.to_ascii_uppercase()
                        } else {
                            host
                        }
                    })
                    .boxed()
            }
        }
    }

    fn covering_hosts() -> impl Strategy<Value = (HostPattern, HostPattern, String)> {
        covering_host_patterns().prop_flat_map(|(outer, inner)| {
            let host = matching_host(&inner);
            (Just(outer), Just(inner), host)
        })
    }

    fn covering_network() -> impl Strategy<Value = (UrlScheme, Option<u16>, Option<u16>)> {
        (
            prop::sample::select(vec![UrlScheme::Https, UrlScheme::Http, UrlScheme::Ssh]),
            prop::sample::select(vec![22, 80, 443, 8080]),
            prop::bool::ANY,
            prop::bool::ANY,
        )
            .prop_map(|(scheme, effective, outer_default, inner_default)| {
                let default = scheme.default_port();
                let encode = |use_default| {
                    if use_default && effective == default {
                        None
                    } else {
                        Some(effective)
                    }
                };
                (scheme, encode(outer_default), encode(inner_default))
            })
    }

    fn net_template() -> NetGrant {
        let policy = Policy::parse(
            "version = 1\n[agent]\nnet = [{ host = \"seed.test\" }]\n",
            &Roots::default(),
        )
        .unwrap();
        policy.grants(&Principal::Agent).unwrap().net[0].clone()
    }

    fn roots(dir: &Path) -> Roots {
        fs::create_dir_all(dir.join("tmp")).unwrap();
        Roots::resolve(
            [
                (RootName::workspace(), dir.to_path_buf()),
                (RootName::new("tmp").unwrap(), dir.join("tmp")),
            ],
            &[],
        )
        .unwrap()
    }

    fn parsed(text: &str, roots: &Roots) -> Policy {
        Policy::parse(text, roots).unwrap()
    }

    fn agent_grants(policy: &Policy) -> &Grants {
        policy.grants(&Principal::Agent).unwrap()
    }

    const BASE: &str = r#"
version = 1

[agent]
fs-read  = [{ root = "workspace", exclude = [".env*"] }]
fs-write = [{ root = "workspace" }]
exec     = { timeout-secs = 30 }
net      = [{ host = "*.example.com" }, { host = "api.other.test" }]
unix-sockets = ["/run/a.sock"]
"#;

    #[test]
    fn a_server_that_asks_for_nothing_inherits_the_agents_reach() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let policy = parsed(
            &format!("{BASE}\nmcp = [{{ server = \"scout\", tools = [\"search\"] }}]\n"),
            &roots,
        );
        let agent = agent_grants(&policy);
        let grant = &agent.mcp[0];
        let narrowed = narrow(agent, &grant.reach, grant.rule.as_str()).unwrap();
        assert_eq!(narrowed.fs_read.len(), agent.fs_read.len());
        assert_eq!(narrowed.fs_write.len(), agent.fs_write.len());
        assert_eq!(narrowed.net.len(), agent.net.len());
        assert!(!agent.unix_sockets.is_empty());
        assert!(narrowed.unix_sockets.is_empty());
        assert!(narrowed.exec.is_some());
        assert!(narrowed.plain.is_empty(), "a server holds no plain scope");
        assert!(narrowed.model_invoke.is_none());
    }

    #[test]
    fn a_server_gets_only_the_root_it_asks_for_with_both_grants_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let policy = parsed(
            &format!(
                "{BASE}\nmcp = [{{ server = \"scout\", tools = [\"search\"], \
                 fs-read = [{{ root = \"workspace\", exclude = [\"secrets\"] }}] }}]\n"
            ),
            &roots,
        );
        let agent = agent_grants(&policy);
        let grant = &agent.mcp[0];
        let narrowed = narrow(agent, &grant.reach, grant.rule.as_str()).unwrap();
        assert_eq!(narrowed.fs_read.len(), 1);
        assert_eq!(narrowed.fs_read[0].root.as_str(), "workspace");
        assert!(narrowed.fs_read[0].excludes(&RelPath::new(".env").unwrap()));
        assert!(narrowed.fs_read[0].excludes(&RelPath::new("secrets/key").unwrap()));
        let mut exclude = narrowed.fs_read[0].exclude.clone();
        exclude.sort();
        assert_eq!(
            exclude,
            [".env*", "secrets"],
            "both grants' exclusions hold"
        );
        assert_eq!(
            narrowed.fs_read[0].rule.as_str(),
            "agent.mcp[0].fs-read[0]",
            "the audit names the line the server's grant was written on"
        );
        assert_eq!(narrowed.fs_write.len(), agent.fs_write.len());
    }

    #[test]
    fn a_server_cannot_ask_for_more_than_the_agent_holds() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        for (body, message) in [
            (
                r#"fs-read = [{ root = "tmp" }]"#,
                "which the agent does not hold",
            ),
            (r#"net = [{ host = "api.nowhere.test" }]"#, "do not cover"),
            (r#"net = [{ host = "example.com" }]"#, "do not cover"),
            (
                r#"net = [{ host = "*.example.com", scheme = "http" }]"#,
                "do not cover",
            ),
        ] {
            let text =
                format!("{BASE}\nmcp = [{{ server = \"scout\", tools = [\"search\"], {body} }}]\n");
            let policy = parsed(&text, &roots);
            let agent = agent_grants(&policy);
            let grant = agent.mcp[0].clone();
            let err = narrow(agent, &grant.reach, grant.rule.as_str()).unwrap_err();
            assert!(err.contains(message), "{body}: {err}");
            assert!(err.contains("agent.mcp[0]"), "{body}: {err}");
        }
    }

    #[test]
    fn a_suffix_grant_covers_what_lies_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let policy = parsed(
            &format!(
                "{BASE}\nmcp = [{{ server = \"scout\", tools = [\"s\"], \
                 net = [{{ host = \"api.example.com\" }}, {{ host = \"*.api.example.com\" }}] }}]\n"
            ),
            &roots,
        );
        let agent = agent_grants(&policy);
        let grant = &agent.mcp[0];
        let narrowed = narrow(agent, &grant.reach, grant.rule.as_str()).unwrap();
        assert_eq!(narrowed.net.len(), 2);
        let text = format!(
            "{BASE}\nmcp = [{{ server = \"s\", tools = [\"t\"], net = [{{ host = \"badexample.com\" }}] }}]\n"
        );
        let policy = parsed(&text, &roots);
        let agent = agent_grants(&policy);
        assert!(narrow(agent, &agent.mcp[0].reach, "agent.mcp[0]").is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn covers_only_admits_hosts_the_outer_grant_matches(
            (scheme, outer_port, inner_port) in covering_network(),
            (outer_host, inner_host, host) in covering_hosts(),
        ) {
            let template = net_template();
            let outer = NetGrant {
                host: outer_host,
                scheme,
                port: outer_port,
                ..template.clone()
            };
            let inner = NetGrant {
                host: inner_host,
                scheme,
                port: inner_port,
                ..template
            };
            prop_assert!(
                covers(&outer, &inner),
                "the generated inner grant must be covered"
            );
            prop_assert!(
                inner.host.matches(&host),
                "the generated host must exercise the inner grant"
            );
            prop_assert!(
                outer.host.matches(&host),
                "{:?} covers {:?}, but only the inner grant matches {:?}",
                outer,
                inner,
                host,
            );
        }
    }
}
