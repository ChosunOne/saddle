use std::fmt::{Display, Write};

use saddle_cap::{Principal, Scope};
use saddle_sandbox::{launch_availability, network_availability};
use serde_json::to_value;

use crate::session::Session;

pub fn report(session: &Session) -> String {
    let setup = &session.setup;
    let mut out = String::new();
    let _ = writeln!(out, "saddle check · live session (local diagnostics only)");
    let _ = writeln!(out, "workspace  {:?}", setup.workspace);
    let _ = writeln!(
        out,
        "profile    {}",
        setup
            .profile
            .as_deref()
            .unwrap_or("none ([agent] as written)")
    );
    let _ = writeln!(
        out,
        "grants     {:?} (sha256 {})",
        setup.policy_path,
        &setup.global_sha256[..16]
    );
    if !setup.policy_text.is_empty() {
        let _ = writeln!(
            out,
            "           workspace override {:?} (sha256 {})",
            setup.workspace_policy_path,
            &setup.policy_sha256[..16]
        );
    }
    let _ = writeln!(out, "roots");
    for (name, path) in session.roots().iter() {
        let _ = writeln!(out, "  {name}: {path:?}");
    }
    let _ = writeln!(out, "effective agent scopes");
    match session.engine.policy().grants(&Principal::Agent) {
        Some(grants) => {
            let _ = writeln!(out, "  {}", names(grants.scopes(), "none"));
            for (scope, roots) in [
                (Scope::FsRead, &grants.fs_read),
                (Scope::FsWrite, &grants.fs_write),
            ] {
                for grant in roots {
                    let _ = write!(out, "  {scope}: {}", grant.root);
                    if !grant.exclude.is_empty() {
                        let _ = write!(out, " exclude {:?}", grant.exclude);
                    }
                    let _ = writeln!(out);
                }
            }
            if let Some(exec) = &grants.exec {
                let _ = writeln!(out, "  exec: timeout {}s", exec.timeout.as_secs());
            }
        }
        None => {
            let _ = writeln!(out, "  none");
        }
    }
    let _ = writeln!(
        out,
        "standard tools (selected delegation; absent entries are disabled)"
    );
    for (name, scopes) in &setup.standard_tools {
        let _ = writeln!(out, "  {name}: {}", names(scopes, "no scopes"));
    }
    match &session.sandbox {
        Ok(abi) => {
            let _ = writeln!(out, "exec       available (landlock ABI {abi})");
        }
        Err(reason) => {
            let _ = writeln!(out, "exec       unavailable: {reason}");
        }
    }
    match network_availability() {
        Ok(what) => {
            let _ = writeln!(
                out,
                "net        a command gets {what} if its network sandbox starts"
            );
        }
        Err(reason) => {
            let _ = writeln!(out, "net        a command has no network: {reason}");
        }
    }
    if !setup.launch_profiles.is_empty() {
        match launch_availability() {
            Ok(()) => {
                let _ = writeln!(out, "launch profiles (sandboxed by default)");
            }
            Err(reason) => {
                let _ = writeln!(
                    out,
                    "launch profiles (sandboxed launches unavailable: {reason})"
                );
            }
        }
        for (name, profile) in &setup.launch_profiles {
            let access = if setup.granted_launch_profiles.contains(name) {
                "granted"
            } else {
                "not granted"
            };
            let mode = if profile.host_execution {
                " (host; not sandboxed)"
            } else {
                ""
            };
            let described = profile
                .description
                .as_deref()
                .map(|description| format!(" · {description}"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {name}: {access}{mode}{described}");
        }
    }
    let _ = writeln!(out, "tool limits (resource budgets, not grants)");
    if let Ok(limits) = to_value(&setup.tool_limits)
        && let Some(limits) = limits.as_object()
    {
        for (name, value) in limits {
            let _ = writeln!(out, "  {name} = {value}");
        }
    }
    let limits = &setup.tool_limits;
    bound(
        out,
        limits
            .text_bytes
            .min(limits.presentation_bytes)
            .min(limits.plugin_output_bytes),
    )
}

pub(crate) fn names(values: impl IntoIterator<Item = impl Display>, empty: &str) -> String {
    let mut names = String::new();
    for (index, item) in values.into_iter().enumerate() {
        if index != 0 {
            names.push_str(", ");
        }
        let _ = write!(names, "{item}");
    }
    if names.is_empty() {
        empty.to_owned()
    } else {
        names
    }
}

fn bound(mut text: String, max: usize) -> String {
    const MARKER: &str = "\n[diagnostic report truncated]\n";
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max.saturating_sub(MARKER.len())));
        text.push_str(&MARKER[..max.min(MARKER.len())]);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{bound, names};

    #[test]
    fn names_keep_the_fallback_and_display_order() {
        assert_eq!(names([] as [&str; 0], "none"), "none");
        assert_eq!(names(["fs-read", "net"], "none"), "fs-read, net");
    }

    #[test]
    fn truncation_respects_the_byte_budget_and_utf8_boundaries() {
        let marker = "\n[diagnostic report truncated]\n";
        let text = "aé".repeat(20);
        assert_eq!(bound(text.clone(), 3), &marker[..3]);
        assert_eq!(bound(text.clone(), marker.len() + 2), format!("a{marker}"));
        assert_eq!(bound(text.clone(), text.len()), text);
    }
}
