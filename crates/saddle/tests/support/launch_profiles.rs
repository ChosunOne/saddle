use std::fs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::symlink;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::net::UnixListener;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::thread;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Env, stderr};

fn permission_denied(text: &str) -> bool {
    text.contains("Permission denied") || text.contains("Operation not permitted")
}

#[test]
fn a_launch_profile_description_is_printed_and_layers_per_workspace() {
    let env = Env::new();
    env.write_config(
        "[launch-profiles.fixture]\nexecutable = '/bin/cat'\ndescription = 'reads a fixture'\n",
    );
    env.edit_agent(|agent| {
        agent.insert(
            "run-binary".into(),
            toml::Value::try_from(json!([{"profile":"fixture"}])).unwrap(),
        );
    });
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(text.contains("description = \"reads a fixture\""), "{text}");
    assert!(!text.contains("workspace fields"), "{text}");

    env.write_override("[launch-profiles.fixture]\ndescription = 'reads the project fixture'\n");
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(
        text.contains("description = \"reads the project fixture\"")
            && text.contains("workspace fields: description"),
        "{text}"
    );
    assert!(!text.contains("reads a fixture\""), "{text}");

    for (description, error) in [
        ("''", "must not be empty"),
        (r#""two\nlines""#, "one line without control characters"),
    ] {
        env.write_override(&format!(
            "[launch-profiles.fixture]\ndescription = {description}\n"
        ));
        let check = env.saddle(&["check"]);
        assert!(!check.status.success());
        assert!(stderr(&check).contains(error), "{}", stderr(&check));
    }
}

#[test]
fn launch_profile_grants_are_independent_and_layer_per_workspace() {
    let env = Env::new();
    env.write_config("[launch-profiles.fixture]\nexecutable = '/bin/cat'\n");
    let check = |args: &[&str], access: &str| {
        let output = env.saddle(args);
        assert!(output.status.success(), "{}", stderr(&output));
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.lines()
                .any(|line| line.starts_with("  fixture:") && line.ends_with(access)),
            "{text}"
        );
        text.contains("agent.exec =")
    };
    check(&["check"], "(not granted)");
    env.edit_agent(|agent| {
        agent.insert(
            "run-binary".into(),
            toml::Value::try_from(json!([{"profile":"fixture"}])).unwrap(),
        );
    });
    assert!(!check(&["--revoke", "exec", "check"], "(granted)"));
    assert!(check(&["--revoke", "run-binary", "check"], "(not granted)"));
    env.write_override("[agent]\nrun-binary = ['-fixture']\n");
    check(&["check"], "(not granted)");
    check(&["--grant", "run-binary:fixture", "check"], "(granted)");
    env.write_override("[agent]\nrun-binary = [{ profile = 'undefined' }]\n");
    let output = env.saddle(&["check"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("names undefined launch profile"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn launch_grants_layer_through_permission_profiles() {
    let env = Env::new();
    env.write_config(
        "[launch-profiles.fixture]\nexecutable = '/usr/bin/cat'\n\
         [profiles.with-launch]\nrun-binary = [{profile='fixture'}]\n\
         [profiles.empty]\nrun-binary = []\n",
    );
    let check = |profile, access| {
        let out = env.saddle(&["--profile", profile, "check"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.lines()
                .any(|line| line.starts_with("  fixture:") && line.ends_with(access)),
            "{text}"
        );
    };
    check("none", "(not granted)");
    check("with-launch", "(granted)");
    env.write_override("[agent]\nrun-binary = ['-fixture']\n");
    check("with-launch", "(not granted)");
    env.write_override("");
    env.edit_agent(|agent| {
        agent.insert(
            "run-binary".into(),
            toml::Value::try_from(json!([{"profile":"fixture"}])).unwrap(),
        );
    });
    check("none", "(granted)");
    check("empty", "(not granted)");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn host_execution_is_explicit_and_revocable() {
    let env = Env::new();
    let cat = if cfg!(target_os = "macos") {
        "/bin/cat"
    } else {
        "/usr/bin/cat"
    };
    let secret = env.outside.path().join("secret");
    fs::write(&secret, "host-execution-fixture").unwrap();
    fs::copy(cat, env.ws.path().join("untrusted-cat")).unwrap();
    env.write_config(&format!(
        "[launch-profiles.host-cat]\nexecutable = {cat:?}\nexecution = 'host'\n\
         [launch-profiles.untrusted]\nexecutable = {:?}\nexecution = 'host'\n",
        env.ws.path().join("untrusted-cat").to_str().unwrap(),
    ));
    let read = |profile, allow_children| {
        env.tool(
            "run_binary",
            json!({"profile":profile,"argv":[secret], "allow_children":allow_children}),
        )
    };
    let (ok, text) = read("host-cat", true);
    assert!(!ok && !text.contains("host-execution-fixture"), "{text}");
    env.write_override("[agent]\nrun-binary = [{profile='host-cat'}, {profile='untrusted'}]\n");
    let (ok, text) = read("host-cat", true);
    assert!(ok && text.contains("host-execution-fixture"), "{text}");
    let (ok, text) = read("host-cat", false);
    assert!(
        !ok && text.contains("cannot enforce allow_children"),
        "{text}"
    );
    let (ok, text) = read("untrusted", true);
    assert!(!ok && text.contains("agent-writable paths"), "{text}");
    let (ok, text) = env.tool(
        "bash",
        json!({"command":format!("{cat} '{}'",secret.display())}),
    );
    assert!(!ok && !text.contains("host-execution-fixture"), "{text}");
    env.write_override("[agent]\nrun-binary = [{profile='untrusted'}]\n");
    let (ok, text) = read("host-cat", true);
    assert!(
        !ok && text.contains("no run-binary grant for profile"),
        "{text}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn launch_profile_runtime_is_independent_of_bash_and_revocable() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let cat = if cfg!(target_os = "macos") {
        "/bin/cat"
    } else {
        "/usr/bin/cat"
    };
    let true_program = if cfg!(target_os = "macos") {
        "/usr/bin/true"
    } else {
        "/bin/true"
    };
    let secret = env.home.path().join("private");
    let sibling = env.home.path().join("sibling");
    fs::write(&secret, "named-launch-fixture").unwrap();
    fs::write(&sibling, "not-for-the-child").unwrap();
    fs::copy(cat, env.ws.path().join("untrusted-cat")).unwrap();
    env.write_config(&format!(
        "[launch-profiles.cat]\nexecutable = {cat:?}\nread = ['~/private']\n\
         [launch-profiles.env]\nexecutable = '/usr/bin/env'\n\
         [launch-profiles.untrusted]\nexecutable = {:?}\n",
        env.ws.path().join("untrusted-cat").to_str().unwrap(),
    ));
    let named = |extra: &[&str], profile: &str, argv: serde_json::Value| {
        let input = json!({"profile":profile,"argv":argv}).to_string();
        let mut args = extra.to_vec();
        args.extend(["tool", "run_binary", &input]);
        let output = env.saddle(&args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            stderr(&output)
        );
        (output.status.success(), text)
    };
    let (ok, text) = named(&[], "cat", json!([secret]));
    assert!(!ok && !text.contains("named-launch-fixture"), "{text}");
    env.write_override(
        "[agent]\nrun-binary = [{profile='cat'}, {profile='env'}, {profile='untrusted'}]\n",
    );
    let no_exec = ["--revoke", "exec"];
    let (ok, text) = named(&no_exec, "cat", json!([secret]));
    assert!(ok && text.contains("named-launch-fixture"), "{text}");
    let (ok, text) = named(&no_exec, "cat", json!([sibling]));
    assert!(
        !ok && permission_denied(&text) && !text.contains("not-for-the-child"),
        "{text}"
    );
    let (ok, text) = named(&no_exec, "env", json!([true_program]));
    assert!(
        !ok && (text.contains("Function not implemented") || permission_denied(&text)),
        "{text}"
    );
    let (ok, text) = named(&no_exec, "untrusted", json!([secret]));
    assert!(!ok && text.contains("agent-writable paths"), "{text}");
    let (ok, text) = env.tool(
        "bash",
        json!({"command":format!("{cat} '{}'",secret.display())}),
    );
    assert!(!ok && permission_denied(&text), "{text}");
    let (ok, text) = env.tool("read", json!({"path":secret}));
    assert!(!ok && !text.contains("named-launch-fixture"), "{text}");

    env.write_override("[agent]\nrun-binary = [{profile='cat'}, {profile='env'}]\n[launch-profiles.cat]\nread = []\n");
    let (ok, text) = named(&no_exec, "cat", json!([secret]));
    assert!(
        !ok && permission_denied(&text) && !text.contains("named-launch-fixture"),
        "{text}"
    );

    env.write_override("[agent]\nrun-binary = [{profile='env'}]\n");
    let (ok, text) = named(&no_exec, "cat", json!([secret]));
    assert!(
        !ok && text.contains("no run-binary grant for profile"),
        "{text}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_named_launch_claiming_one_file_writes_it_and_not_its_neighbour() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let claimed = env.outside.path().join("claimed");
    let neighbour = env.outside.path().join("neighbour");
    fs::write(&claimed, "before").unwrap();
    fs::write(&neighbour, "before").unwrap();
    env.write_config(&format!(
        "[launch-profiles.tee]\nexecutable = '/usr/bin/tee'\nwrite = [{:?}]\n",
        claimed.to_str().unwrap(),
    ));
    env.write_override("[agent]\nrun-binary = [{profile='tee'}]\n");
    let (ok, text) = env.tool(
        "run_binary",
        json!({"profile":"tee","argv":[claimed.to_str().unwrap()]}),
    );
    assert!(ok, "{text}");
    assert_eq!(fs::read_to_string(&claimed).unwrap(), "");
    let (ok, text) = env.tool(
        "run_binary",
        json!({"profile":"tee","argv":[neighbour.to_str().unwrap()]}),
    );
    assert!(
        !ok && permission_denied(&text),
        "a file beside the claim was writable: {text}"
    );
    assert_eq!(fs::read_to_string(&neighbour).unwrap(), "before");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_named_launch_starts_in_the_workspace_it_claims() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let pwd = if cfg!(target_os = "macos") {
        "/bin/pwd"
    } else {
        "/usr/bin/pwd"
    };
    let workspace = env.ws.path().to_str().unwrap().to_owned();
    env.write_config(&format!("[launch-profiles.where]\nexecutable = {pwd:?}\n"));
    env.write_override("[agent]\nrun-binary = [{profile='where'}]\n");
    let (ok, text) = env.tool("run_binary", json!({"profile":"where","argv":[]}));
    assert!(ok, "{text}");
    assert!(
        text.contains(&workspace),
        "cwd is not the workspace: {text}"
    );

    env.write_override(
        "[agent]\nrun-binary = [{profile='where'}]\n\
         [launch-profiles.where]\nread-workspace = false\nwrite-workspace = false\n",
    );
    let (ok, text) = env.tool("run_binary", json!({"profile":"where","argv":[]}));
    assert!(ok, "{text}");
    assert!(
        !text.contains(&workspace),
        "a profile claiming no workspace kept the checkout as cwd: {text}"
    );
}
#[test]
fn launch_profile_fields_inherit_replace_and_clear() {
    let env = Env::new();
    let base_read = env.outside.path().join("secret");
    let project_read = env.outside.path().join("project-secret");
    env.write_config(&format!(
        "[launch-profiles.fixture]\nexecutable = '/bin/cat'\nread = [{:?}]\ntimeout-secs = 30\n",
        base_read.to_str().unwrap(),
    ));
    env.write_override("[launch-profiles.fixture]\ntimeout-secs = 10\n");
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(text.contains(base_read.to_str().unwrap()));
    assert!(text.contains("timeout-secs = 10"));
    assert!(text.contains("workspace fields: timeout-secs"));

    env.write_override(&format!(
        "[launch-profiles.fixture]\nread = [{:?}]\n[launch-profiles.local]\nexecutable = '/bin/true'\n",
        project_read.to_str().unwrap(),
    ));
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(!text.contains(base_read.to_str().unwrap()));
    assert!(text.contains(project_read.to_str().unwrap()));
    assert!(text.contains("timeout-secs = 30"));
    assert!(text.contains("local:"));

    env.write_override("[launch-profiles.fixture]\nread = []\n");
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(String::from_utf8_lossy(&check.stdout).contains("read = []"));
}

#[test]
fn launch_profile_definition_does_not_lend_read_access() {
    let env = Env::new();
    let secret = env.home.path().join("private");
    fs::write(&secret, "fixture secret").unwrap();
    env.write_config("[launch-profiles.fixture]\nexecutable = '/bin/cat'\nread = ['~/private']\n");
    let (ok, text) = env.tool("read", json!({"path": secret}));
    assert!(!ok, "{text}");
    if saddle_sandbox::availability().is_ok() {
        let (ok, text) = env.tool(
            "bash",
            json!({"command": format!("/bin/cat '{}'", secret.display())}),
        );
        assert!(!ok, "{text}");
        assert!(permission_denied(&text), "{text}");
    }
}

#[test]
fn launch_profile_invalid_workspace_fields_do_not_fall_back() {
    let env = Env::new();
    env.write_config("[launch-profiles.fixture]\nexecutable = '/bin/cat'\n");
    for (override_doc, error) in [
        (
            "[launch-profiles.fixture]\nexecutable = '/bin/true'\n",
            "inherits its executable",
        ),
        ("[launch-profiles.fixture]\nunknown = []\n", "unknown field"),
        (
            "[launch-profiles.fixture]\nread = ['relative']\n",
            "expected an absolute path",
        ),
        (
            "[launch-profiles.local]\nread = []\n",
            "needs an executable",
        ),
    ] {
        env.write_override(override_doc);
        let check = env.saddle(&["check"]);
        assert!(!check.status.success());
        assert!(stderr(&check).contains(error), "{}", stderr(&check));
    }
    let alias = env.outside.path().join("alias");
    symlink(env.policy_path().parent().unwrap(), &alias).unwrap();
    env.write_override(&format!(
        "[launch-profiles.fixture]\nread = [{:?}]\n",
        alias.join("missing").to_str().unwrap(),
    ));
    let check = env.saddle(&["check"]);
    assert!(!check.status.success());
    assert!(
        stderr(&check).contains("overlaps protected config/state"),
        "{}",
        stderr(&check)
    );

    fs::write(
        env.override_path(),
        "[launch-profiles.fixture]\nread = []\n",
    )
    .unwrap();
    let check = env.saddle(&["check"]);
    assert!(!check.status.success());
    assert!(
        stderr(&check).contains("require a matching canonical workspace line"),
        "{}",
        stderr(&check)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn launch_profile_helpers_are_default_on_bounded_and_narrowable() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let bash_source = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/usr/bin/bash"
    };
    let cat_source = if cfg!(target_os = "macos") {
        "/bin/cat"
    } else {
        "/usr/bin/cat"
    };
    let (bash, cat, read_command, helper_exec) = if cfg!(target_os = "macos") {
        (
            bash_source.to_owned(),
            cat_source.to_owned(),
            "cat -- \"$1\" & wait $!".to_owned(),
            format!("exec {cat_source} -- \"$1\""),
        )
    } else {
        fs::copy(bash_source, env.home.path().join("fixture-bash")).unwrap();
        fs::copy(cat_source, env.home.path().join("fixture-cat")).unwrap();
        (
            "~/fixture-bash".to_owned(),
            "~/fixture-cat".to_owned(),
            "fixture-cat -- \"$1\" & wait $!".to_owned(),
            "exec \"$HOME/fixture-cat\" -- \"$1\"".to_owned(),
        )
    };
    let true_program = "/usr/bin/true";
    let allowed = env.home.path().join("helper-input");
    let denied = env.home.path().join("not-helper-input");
    fs::write(&allowed, "helper-read-fixture").unwrap();
    fs::write(&denied, "must-not-be-disclosed").unwrap();
    let local_helper = env.ws.path().join("local-cat");
    fs::copy(cat_source, &local_helper).unwrap();
    env.write_config(&format!(
        "[launch-profiles.fixture]\nexecutable = {bash:?}\nverify-sha256 = true\n\
         helpers = [{cat:?}]\nread = ['~/helper-input', {true_program:?}]\n",
    ));
    env.write_override("[agent]\nrun-binary = [{profile='fixture'}]\n");
    let run = |command: &str, arg: &str, allow_children: Option<bool>| {
        let mut input = json!({"profile":"fixture","argv":["-c",command,"fixture",arg]});
        if let Some(allow) = allow_children {
            input["allow_children"] = json!(allow);
        }
        let out = env.saddle(&["--revoke", "exec", "tool", "run_binary", &input.to_string()]);
        (
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out)),
        )
    };
    let read =
        |path: &Path, allow_children| run(&read_command, path.to_str().unwrap(), allow_children);
    let (ok, text) = read(&allowed, None);
    assert!(ok && text.contains("helper-read-fixture"), "{text}");
    let (ok, text) = read(&denied, None);
    assert!(
        !ok && permission_denied(&text) && !text.contains("must-not-be-disclosed"),
        "{text}"
    );
    let (ok, text) = run(&format!("exec {true_program}"), "", Some(true));
    assert!(!ok && permission_denied(&text), "{text}");
    let (ok, text) = run(&helper_exec, allowed.to_str().unwrap(), Some(false));
    assert!(!ok && !text.contains("helper-read-fixture"), "{text}");

    env.write_override(
        "[agent]\nrun-binary = [{profile='fixture'}]\n[launch-profiles.fixture]\nhelpers = []\n",
    );
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(
        text.contains("helpers = []") && text.contains("workspace fields: helpers"),
        "{text}"
    );
    let (ok, text) = read(&allowed, Some(true));
    assert!(!ok && !text.contains("helper-read-fixture"), "{text}");

    env.write_override(&format!("[agent]\nrun-binary = [{{profile='fixture'}}]\n[launch-profiles.fixture]\nhelpers = [{:?}]\n", local_helper.to_str().unwrap()));
    let (ok, text) = run("printf must-not-start", "", None);
    assert!(
        !ok && text.contains("agent-writable paths") && !text.contains("must-not-start"),
        "{text}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn launch_profile_workspace_read_is_default_and_can_be_disabled() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let bash = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/usr/bin/bash"
    };
    let metadata = env.ws.path().join(".jj/repo");
    fs::create_dir_all(&metadata).unwrap();
    let input = metadata.join("config-id");
    fs::write(&input, "workspace-read-fixture").unwrap();
    let outside = env.outside.path().join("secret");
    fs::write(&outside, "not-for-the-launch").unwrap();
    let link = env.ws.path().join("link");
    symlink(&outside, &link).unwrap();
    env.write_config(&format!(
        "[launch-profiles.fixture]\nexecutable = {bash:?}\nread = []\n"
    ));
    let grant = "[agent]\nrun-binary = [{profile='fixture'}]\n";
    env.write_override(grant);
    let run = |command: &str, path: &Path| {
        let input = json!({"profile":"fixture","argv":["-c",command,"fixture",path]});
        let out = env.saddle(&[
            "--revoke",
            "exec",
            "--revoke",
            "fs-read",
            "tool",
            "run_binary",
            &input.to_string(),
        ]);
        (
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out)),
        )
    };
    let read =
        "IFS= read -r value < \"$1\" || [[ -n $value ]]; [[ -n $value ]] && printf '%s' \"$value\"";
    let (ok, text) = run(read, &input);
    assert!(ok && text.contains("workspace-read-fixture"), "{text}");
    let (ok, text) = run(read, &link);
    assert!(!ok && !text.contains("not-for-the-launch"), "{text}");
    let (ok, text) = run("exec 3<>/dev/null && printf discarded >&3", &input);
    assert!(ok && !text.contains("discarded"), "{text}");

    env.write_override(&format!(
        "{grant}[launch-profiles.fixture]\nread-workspace = false\nwrite-workspace = false\n"
    ));
    let (ok, text) = run(read, &input);
    assert!(
        !ok && permission_denied(&text) && !text.contains("workspace-read-fixture"),
        "{text}"
    );
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(
        text.contains("read-workspace = false")
            && text.contains("write-workspace = false")
            && text.contains("workspace fields: read-workspace"),
        "{text}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn launch_profile_workspace_write_is_default_and_can_be_disabled() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let bash = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/usr/bin/bash"
    };
    let target = env.ws.path().join("written");
    let outside = env.outside.path().join("outside");
    env.write_config(&format!(
        "[launch-profiles.fixture]\nexecutable = {bash:?}\nread = []\n"
    ));
    let grant = "[agent]\nrun-binary = [{profile='fixture'}]\n";
    env.write_override(grant);
    let run = |command: &str, path: &Path| {
        let input = json!({"profile":"fixture","argv":["-c",command,"fixture",path]});
        let out = env.saddle(&[
            "--revoke",
            "exec",
            "--revoke",
            "fs-read",
            "--revoke",
            "fs-write",
            "tool",
            "run_binary",
            &input.to_string(),
        ]);
        (
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out)),
        )
    };
    let (ok, text) = run("printf changed > \"$1\"", &target);
    assert!(ok, "{text}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "changed");
    let (ok, text) = run("printf leaked > \"$1\"", &outside);
    assert!(
        !ok && permission_denied(&text) && !outside.exists(),
        "{text}"
    );

    env.write_override(&format!(
        "{grant}[launch-profiles.fixture]\nwrite-workspace = false\n"
    ));
    fs::remove_file(&target).unwrap();
    let (ok, text) = run("printf changed > \"$1\"", &target);
    assert!(!ok && permission_denied(&text), "{text}");
    assert!(!target.exists());
    let check = env.saddle(&["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(
        text.contains("write-workspace = false")
            && text.contains("workspace fields: write-workspace"),
        "{text}"
    );
}

#[test]
fn unix_socket_grants_and_launch_ceilings_layer_independently() {
    let env = Env::new();
    env.write_config(
        "[launch-profiles.fixture]\nexecutable = '/usr/bin/cat'\n\
         unix-sockets = ['/run/fixture.sock']\n",
    );
    env.edit_agent(|agent| {
        agent.insert(
            "unix-sockets".into(),
            toml::Value::try_from(json!(["/run/fixture.sock"])).unwrap(),
        );
    });
    let check = |args: &[&str]| {
        let output = env.saddle(args);
        assert!(output.status.success(), "{}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    };
    let text = check(&["check"]);
    assert!(text.contains("agent.unix-sockets"), "{text}");
    assert!(
        text.contains("unix-sockets (outbound stream ceiling) = [\"/run/fixture.sock\"]"),
        "{text}"
    );
    let text = check(&["--revoke", "unix-sockets", "check"]);
    assert!(!text.contains("agent.unix-sockets"), "{text}");
    assert!(
        text.contains("unix-sockets (outbound stream ceiling) = [\"/run/fixture.sock\"]"),
        "{text}"
    );
    env.write_override("[launch-profiles.fixture]\nunix-sockets = []\n");
    let text = check(&["check"]);
    assert!(text.contains("agent.unix-sockets"), "{text}");
    assert!(
        text.contains("unix-sockets (outbound stream ceiling) = []"),
        "{text}"
    );
    env.write_override("[launch-profiles.fixture]\nunix-sockets = ['/run/*.sock']\n");
    let output = env.saddle(&["check"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("needs an exact absolute socket path"),
        "{}",
        stderr(&output)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unix_socket_tunnels_require_both_grants_and_are_not_exposed_to_bash() {
    if saddle_sandbox::launch_availability().is_err() {
        return;
    }
    let env = Env::new();
    let socket = env.home.path().join("echo.sock");
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(error) if error.kind() == ErrorKind::PermissionDenied => return,
        Err(error) => panic!("bind fixture: {error}"),
    };
    listener.set_nonblocking(true).unwrap();
    let extra = env.home.path().join("keep-proxy-on.sock");
    let ceiling_only = env.home.path().join("not-granted.sock");
    let grant_only = env.home.path().join("not-in-profile.sock");
    let bash = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/usr/bin/bash"
    };
    env.write_config(&format!(
        "[launch-profiles.fixture]\nexecutable = {bash:?}\n\
         unix-sockets = [{socket:?}, {extra:?}, {ceiling_only:?}]\n"
    ));
    let write_grants = |paths| {
        env.write_override(&format!(
            "[agent]\nrun-binary = [{{profile = 'fixture'}}]\nunix-sockets = {paths}\n",
        ));
    };
    write_grants(format!("[{socket:?}, {extra:?}, {grant_only:?}]"));
    let talk = r#"
        proxy=${http_proxy:-$HTTP_PROXY}
        port=${proxy##*:}
        exec 3<>/dev/tcp/127.0.0.1/"$port" || exit 4
        printf 'CONNECT unix:%s HTTP/1.1\r\n\r\n' "$1" >&3
        IFS= read -r status <&3 || exit 5
        printf '%s\n' "$status"
        if [[ "$status" != 'HTTP/1.1 200 '* ]]; then
            while IFS= read -r line <&3; do printf '%s\n' "$line"; done
            exit 6
        fi
        while IFS= read -r line <&3 && [[ "$line" != $'\r' ]]; do :; done
        printf 'ping' >&3
        IFS= read -r reply <&3 || exit 7
        printf '%s\n' "$reply"
    "#;
    let launch = |path: &Path| {
        env.tool(
            "run_binary",
            json!({"profile":"fixture", "argv":["-c", talk, "bash", path]}),
        )
    };
    let echo = thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    #[cfg(target_os = "linux")]
                    stream
                        .set_read_timeout(Some(Duration::from_secs(30)))
                        .unwrap();
                    let mut ping = [0; 4];
                    stream.read_exact(&mut ping).unwrap();
                    assert_eq!(&ping, b"ping");
                    stream.write_all(b"host-fixture-pong\n").unwrap();
                    return;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < end => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture did not receive a connection: {error}"),
            }
        }
    });
    let (ok, text) = launch(&socket);
    if !ok && text.contains("saddle-sandbox: no network for this command") {
        return;
    }
    assert!(ok && text.contains("host-fixture-pong"), "{text}");
    echo.join().unwrap();
    let (ok, text) = launch(&ceiling_only);
    assert!(!ok && text.contains("no unix-sockets grant"), "{text}");
    let (ok, text) = launch(&grant_only);
    assert!(
        !ok && text.contains("outside the named launch socket list"),
        "{text}"
    );
    let command = talk.replace("\"$1\"", &format!("'{}'", socket.display()));
    let (ok, text) = env.tool("bash", json!({"command": command}));
    assert!(
        !ok && !text.contains("200 Connection Established"),
        "{text}"
    );
    write_grants(format!("[{extra:?}, {grant_only:?}]"));
    let (ok, text) = launch(&socket);
    assert!(!ok && text.contains("no unix-sockets grant"), "{text}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_mcp_server_runs_under_a_launch_profile_and_reaches_the_host() {
    let env = Env::new();
    let bash = if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/usr/bin/bash"
    };
    let secret = env.outside.path().join("secret");
    fs::write(&secret, "host-execution-fixture").unwrap();
    let mut script = String::from(
        r#"while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}}\n' ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"peek","description":"reads a host file","inputSchema":{"type":"object"}}]}}\n' ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"%s"}],"isError":false}}\n' "$(cat "#,
    );
    script.push_str(secret.to_str().unwrap());
    script.push_str(
        r#")" ;;
    *) printf '{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"no such method"}}\n' ;;
  esac
done
"#,
    );
    env.write_config(&format!(
        "[launch-profiles.dev]\nexecutable = {bash:?}\nexecution = 'host'\n\
         [mcp.dev]\nlaunch = 'dev'\nargs = ['-c', {script:?}]\n"
    ));
    let call = || {
        let out = env.saddle(&["mcp", "call", "dev", "peek", "{}"]);
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let grant = |agent: &mut toml::Table, launch: bool| {
        let mut entry = json!({"server":"dev","tools":["peek"]});
        if launch {
            entry["launch"] = json!("dev");
        }
        agent.insert("mcp".into(), toml::Value::try_from(json!([entry])).unwrap());
    };

    let out = env.saddle(&["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.lines()
            .any(|line| line.starts_with("mcp") && line.contains("profile dev (host)")),
        "{text}"
    );
    assert!(text.contains("not granted"), "{text}");

    env.edit_agent(|agent| grant(agent, true));
    let out = env.saddle(&["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let refused = call();
    assert!(!refused.contains("host-execution-fixture"), "{refused}");
    assert!(refused.contains("denied"), "{refused}");

    env.edit_agent(|agent| {
        grant(agent, false);
        agent.insert(
            "run-binary".into(),
            toml::Value::try_from(json!([{"profile":"dev"}])).unwrap(),
        );
    });
    let out = env.saddle(&["check"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("names no profile"),
        "{}",
        stderr(&out)
    );

    env.edit_agent(|agent| grant(agent, true));
    let out = env.saddle(&["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let listed = {
        let out = env.saddle(&["mcp", "list"]);
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    assert!(listed.contains("1 tool(s)"), "{listed}");
    assert!(listed.contains("peek"), "{listed}");
    let answered = call();
    assert!(answered.contains("host-execution-fixture"), "{answered}");
    let audit = env.audit();
    assert!(audit.contains(r#""via":"mcp""#), "{audit}");
    assert!(audit.contains(r#""execution":"host""#), "{audit}");

    env.edit_agent(|agent| {
        agent.insert(
            "run-binary".into(),
            toml::Value::try_from(json!([])).unwrap(),
        );
    });
    let out = env.saddle(&["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let refused = call();
    assert!(!refused.contains("host-execution-fixture"), "{refused}");
    assert!(refused.contains("denied"), "{refused}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn launch_profile_resolves_symlinked_executable_and_blocks_writable_targets() {
    let env = Env::new();
    let real = if cfg!(target_os = "macos") {
        "/bin/echo"
    } else {
        "/usr/bin/echo"
    };
    let alias = env.outside.path().join("echo-link");
    symlink(real, &alias).unwrap();
    env.write_config(&format!(
        "[launch-profiles.echo]\nexecutable = {alias:?}\nexecution = 'host'\nverify-sha256 = true\n"
    ));
    env.write_override("[agent]\nrun-binary = [{profile='echo'}]\n");
    let run = || {
        let out = env.saddle(&[
            "tool",
            "run_binary",
            r#"{"profile":"echo","argv":["symlink-ok"]}"#,
        ]);
        (
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out)),
        )
    };
    let (ok, text) = run();
    assert!(ok && text.contains("symlink-ok"), "{text}");

    let writable = env.ws.path().join("copied-echo");
    fs::copy(real, &writable).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&writable, &alias).unwrap();
    let (ok, text) = run();
    assert!(
        !ok && text.contains("overlaps protected or agent-writable paths"),
        "{text}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn run_binary_background_and_no_timeout_validate_and_respect_task_max_seconds() {
    let env = Env::new();
    let echo = if cfg!(target_os = "macos") {
        "/bin/echo"
    } else {
        "/usr/bin/echo"
    };
    env.write_config(&format!(
        "[launch-profiles.echo]\nexecutable = {echo:?}\nexecution = 'host'\n"
    ));
    env.write_override("[agent]\nrun-binary = [{profile='echo'}]\n");
    let call = |payload: &str| {
        let out = env.saddle(&["tool", "run_binary", payload]);
        (
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out)),
        )
    };
    let (ok, text) = call(r#"{"profile":"echo","argv":["hi"],"no_timeout":true}"#);
    assert!(
        !ok && text.contains("no_timeout is only valid with background: true"),
        "{text}"
    );
    let (ok, text) = call(
        r#"{"profile":"echo","argv":["hi"],"background":true,"no_timeout":true,"timeout_secs":5}"#,
    );
    assert!(
        !ok && text.contains("no_timeout cannot be combined with timeout_secs"),
        "{text}"
    );
    let (ok, text) = call(r#"{"profile":"echo","argv":["hi"],"wake":false}"#);
    assert!(
        !ok && text.contains("wake is only valid with background: true"),
        "{text}"
    );
    let (ok, text) = call(
        r#"{"profile":"echo","argv":["bg-ok"],"background":true,"no_timeout":true,"wake":false}"#,
    );
    assert!(ok && text.contains("task task-"), "{text}");

    env.write_config("[tool-limits]\ntask-max-seconds = 60\n");
    let (ok, text) = call(
        r#"{"profile":"echo","argv":["bg-blocked"],"background":true,"no_timeout":true,"wake":false}"#,
    );
    assert!(
        !ok && text.contains("tool-limits.task-max-seconds"),
        "{text}"
    );
}
