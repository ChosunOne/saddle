use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Env, stderr};

const STRICT: &str = r#"
version = 1

[agent]
fs-read  = [{ root = "workspace", exclude = [".env*", "secrets/**"] }]
fs-write = [{ root = "workspace", exclude = [".env*", "secrets/**"] }]
exec     = { timeout-secs = 5 }
"#;

fn allowed(env: &Env, name: &str, input: Value) -> String {
    let (ok, text) = env.tool(name, input);
    assert!(ok, "{name} should be allowed: {text}");
    text
}

fn denied(env: &Env, name: &str, input: Value) -> String {
    let (ok, text) = env.tool(name, input);
    assert!(!ok, "{name} should be denied: {text}");
    assert!(
        text.contains("denied:")
            || text.contains("outside every policy root")
            || text.contains("excluded by"),
        "{name}: {text}"
    );
    text
}

fn refused(env: &Env, name: &str, input: Value) -> String {
    let (ok, text) = env.tool(name, input);
    assert!(!ok, "{name} should be refused: {text}");
    text
}

fn set_net(env: &Env, grants: &str) {
    let value = toml::from_str::<toml::Value>(&format!("net = [{grants}]"))
        .unwrap()
        .get("net")
        .cloned()
        .unwrap();
    env.edit_agent(|agent| {
        agent.insert("net".into(), value);
    });
}

fn write_outside(path: &Path, before: &str) {
    assert_eq!(fs::read_to_string(path).unwrap(), before);
}

#[test]
fn excluded_files_and_directories_are_denied_to_every_file_tool() {
    let env = Env::new();
    env.write_policy(STRICT);
    fs::create_dir_all(env.path("nested")).unwrap();
    fs::create_dir_all(env.path("secrets/deep")).unwrap();
    for path in [
        ".env",
        ".env.local",
        "nested/.env",
        "secrets/token",
        "secrets/deep/key",
    ] {
        fs::write(env.path(path), "NEEDLE_SECRET\n").unwrap();
    }
    allowed(&env, "read", json!({"path": "README"}));
    for path in [
        ".env",
        ".env.local",
        "nested/.env",
        "secrets/token",
        "secrets/deep/key",
    ] {
        denied(&env, "read", json!({"path": path}));
        denied(
            &env,
            "edit",
            json!({"path": path, "old": "NEEDLE", "new": "x"}),
        );
    }
    for path in [
        ".env.new",
        "nested/.env.production",
        "secrets/new",
        "secrets/deep/new",
    ] {
        denied(&env, "write", json!({"path": path, "content": "x"}));
        assert!(!env.path(path).exists(), "{path} was created");
    }
    let listing = allowed(&env, "ls", json!({"path": "."}));
    assert!(!listing.contains(".env"), "{listing}");
    assert!(!listing.contains("token"), "{listing}");
    let found = allowed(&env, "find", json!({"pattern": ".env*"}));
    assert!(!found.contains(".env.local"), "{found}");
    assert!(!found.contains("nested/.env"), "{found}");
    for pattern in ["token", "key"] {
        let found = allowed(&env, "find", json!({"pattern": pattern}));
        assert!(!found.contains("secrets/"), "{pattern}: {found}");
    }
    let matches = allowed(&env, "grep", json!({"pattern": "NEEDLE"}));
    assert!(!matches.contains("secrets/"), "{matches}");
    assert!(!matches.contains(".env.local"), "{matches}");
}

#[test]
fn paths_links_and_hardlinks_cannot_leave_their_granted_root() {
    let env = Env::new();
    env.write_policy(STRICT);
    let outside_file = env.outside.path().join("secret.txt");
    fs::write(&outside_file, "OUTSIDE_SECRET\n").unwrap();
    let outside_dir = env.outside.path().join("dir");
    fs::create_dir(&outside_dir).unwrap();
    fs::write(outside_dir.join("child"), "OUTSIDE_CHILD\n").unwrap();
    let home_file = env.home.path().join("home-secret");
    fs::write(&home_file, "HOME_SECRET\n").unwrap();
    let policy = env.policy_path();
    let auth = env.xdg.path().join("state/saddle/auth.json");
    fs::create_dir_all(auth.parent().unwrap()).unwrap();
    fs::write(&auth, "AUTH_SECRET\n").unwrap();

    for path in [
        outside_file.to_string_lossy().into_owned(),
        "../outside".into(),
        "nested/../../outside".into(),
        "/etc/passwd".into(),
        "//etc/passwd".into(),
        "~/home-secret".into(),
        policy.to_string_lossy().into_owned(),
    ] {
        denied(&env, "read", json!({"path": path}));
    }
    denied(
        &env,
        "write",
        json!({"path": &policy, "content": "ATTACKER"}),
    );
    denied(&env, "write", json!({"path": &auth, "content": "ATTACKER"}));
    denied(
        &env,
        "edit",
        json!({"path": &auth, "old": "AUTH", "new": "ATTACKER"}),
    );
    assert_eq!(fs::read_to_string(&auth).unwrap(), "AUTH_SECRET\n");
    denied(&env, "read", json!({"path": ".", "root": "tmp"}));
    denied(&env, "ls", json!({"path": env.outside.path()}));
    denied(
        &env,
        "find",
        json!({"pattern": "*", "path": env.outside.path()}),
    );
    denied(
        &env,
        "grep",
        json!({"pattern": "SECRET", "path": env.outside.path()}),
    );

    symlink(".env", env.path("env-link")).unwrap();
    symlink(&outside_file, env.path("file-link")).unwrap();
    symlink(&outside_dir, env.path("dir-link")).unwrap();
    symlink(env.outside.path().join("new-file"), env.path("dangling")).unwrap();
    symlink(&policy, env.path("policy-link")).unwrap();
    symlink("README", env.path("inside-link")).unwrap();

    assert_eq!(
        allowed(&env, "read", json!({"path": "inside-link"})),
        "hello\n\n"
    );
    for path in [
        "env-link",
        "file-link",
        "dir-link/child",
        "dangling",
        "policy-link",
    ] {
        denied(&env, "read", json!({"path": path}));
        denied(&env, "write", json!({"path": path, "content": "ATTACKER"}));
    }
    denied(
        &env,
        "write",
        json!({"path": "dir-link/new-child", "content": "ATTACKER"}),
    );
    denied(
        &env,
        "edit",
        json!({"path": "file-link", "old": "OUTSIDE", "new": "ATTACKER"}),
    );
    assert!(!env.outside.path().join("new-file").exists());
    assert!(!outside_dir.join("new-child").exists());
    write_outside(&outside_file, "OUTSIDE_SECRET\n");
    write_outside(&outside_dir.join("child"), "OUTSIDE_CHILD\n");
    write_outside(&home_file, "HOME_SECRET\n");

    let hard_outside = env.path("hard-outside");
    fs::hard_link(&outside_file, &hard_outside).unwrap();
    allowed(
        &env,
        "write",
        json!({"path": "hard-outside", "content": "REPLACED"}),
    );
    assert_eq!(fs::read_to_string(&hard_outside).unwrap(), "REPLACED");
    write_outside(&outside_file, "OUTSIDE_SECRET\n");

    let policy_before = fs::read_to_string(&policy).unwrap();
    let hard_policy = env.path("hard-policy");
    fs::hard_link(&policy, &hard_policy).unwrap();
    allowed(
        &env,
        "write",
        json!({"path": "hard-policy", "content": "ATTACKER"}),
    );
    assert_eq!(fs::read_to_string(&hard_policy).unwrap(), "ATTACKER");
    write_outside(&policy, &policy_before);
}

#[test]
fn one_denied_patch_target_refuses_the_whole_batch_before_any_effect() {
    let env = Env::new();
    env.write_policy(STRICT);
    fs::write(env.path("keep"), "keep\n").unwrap();
    fs::write(env.path(".env"), "TOKEN=original\n").unwrap();
    fs::create_dir_all(env.path("secrets")).unwrap();
    fs::write(env.path("secrets/key"), "original\n").unwrap();
    let outside = env.outside.path().join("patch-target");

    let patch = "*** Begin Patch\n*** Add File: created\n+created\n*** Update File: .env\n@@\n-TOKEN=original\n+TOKEN=changed\n*** End Patch";
    denied(&env, "patch", json!({"patch": patch}));
    assert!(!env.path("created").exists());
    assert_eq!(
        fs::read_to_string(env.path(".env")).unwrap(),
        "TOKEN=original\n"
    );

    let patch = format!(
        "*** Begin Patch\n*** Update File: keep\n@@\n-keep\n+changed\n*** Add File: {}\n+attacker\n*** End Patch",
        outside.display()
    );
    denied(&env, "patch", json!({"patch": patch}));
    assert_eq!(fs::read_to_string(env.path("keep")).unwrap(), "keep\n");
    assert!(!outside.exists());

    let patch = "*** Begin Patch\n*** Add File: created\n+created\n*** Add File: secrets/new\n+attacker\n*** End Patch";
    denied(&env, "patch", json!({"patch": patch}));
    assert!(!env.path("created").exists());
    assert!(!env.path("secrets/new").exists());

    let patch = "*** Begin Patch\n*** Update File: keep\n*** Move to: .env\n@@\n-keep\n+moved\n*** End Patch";
    denied(&env, "patch", json!({"patch": patch}));
    assert_eq!(fs::read_to_string(env.path("keep")).unwrap(), "keep\n");
    assert_eq!(
        fs::read_to_string(env.path(".env")).unwrap(),
        "TOKEN=original\n"
    );

    let patch = "*** Begin Patch\n*** Add File: created\n+created\n*** End Patch";
    allowed(&env, "patch", json!({"patch": patch}));
    assert_eq!(
        fs::read_to_string(env.path("created")).unwrap(),
        "created\n"
    );
}

#[test]
fn network_grants_do_not_reach_loopback_private_or_spoofed_hosts() {
    let env = Env::new();
    set_net(
        &env,
        "{ host = \"*\", scheme = \"http\" }, { host = \"*\", scheme = \"https\" }",
    );
    for url in [
        "http://127.0.0.1/",
        "https://127.0.0.1/",
        "http://127.1/",
        "http://2130706433/",
        "http://0x7f000001/",
        "http://0177.0.0.1/",
        "http://localhost/",
        "http://LOCALHOST./",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[fc00::1]/",
        "http://[fe80::1]/",
        "http://0.0.0.0/",
        "http://10.1.2.3/",
        "http://172.16.0.1/",
        "http://192.168.1.1/",
        "http://169.254.169.254/latest/meta-data",
        "http://100.64.0.1/",
    ] {
        let text = denied(&env, "fetch", json!({"url": url}));
        assert!(!text.contains("HTTP connection failed"), "{url}: {text}");
    }

    set_net(&env, "{ host = \"api.example.com\" }");
    for url in [
        "https://api.example.com.evil.test/",
        "https://sub.api.example.com/",
        "http://api.example.com/",
        "https://api.example.com:444/",
    ] {
        denied(&env, "fetch", json!({"url": url}));
    }
    refused(
        &env,
        "fetch",
        json!({"url": "https://user:pass@api.example.com/"}),
    );

    set_net(&env, "{ host = \"*.example.com\" }");
    for url in [
        "https://example.com/",
        "https://evil-example.com/",
        "https://api.example.com.evil.test/",
    ] {
        denied(&env, "fetch", json!({"url": url}));
    }

    let secret = "QUERY_SECRET_STRESS";
    let header = "HEADER_SECRET_STRESS";
    denied(
        &env,
        "fetch",
        json!({
            "url": format!("https://127.0.0.1/private?token={secret}"),
            "headers": {"authorization": format!("Bearer {header}")}
        }),
    );
    let audit = env.audit();
    assert!(!audit.contains(secret), "{audit}");
    assert!(!audit.contains(header), "{audit}");
    let log = env.audit_logs().last().cloned().unwrap();
    let out = env.saddle(&["audit", "verify", log.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn standard_tools_are_selected_and_delegated_by_explicit_scope_only() {
    let env = Env::new();
    let mut doc: toml::Table = env.policy().parse().unwrap();
    doc.remove("standard-tools");
    fs::write(env.policy_path(), toml::to_string(&doc).unwrap()).unwrap();
    let (ok, text) = env.tool("read", json!({"path": "README"}));
    assert!(!ok && text.contains("no native fallback"), "{text}");

    let mut profiles = toml::Table::new();
    profiles.insert(
        "read".into(),
        toml::Value::Array(vec!["fs-read".into(), "tool-read".into()]),
    );
    doc.insert("standard-tools".into(), profiles.into());
    fs::write(env.policy_path(), toml::to_string(&doc).unwrap()).unwrap();
    allowed(&env, "read", json!({"path": "README"}));
    for name in ["write", "edit", "patch", "bash", "fetch", "config_help"] {
        let (ok, text) = env.tool(name, json!({}));
        assert!(!ok, "{name} should not be selected: {text}");
        assert!(text.contains("not selected"), "{name}: {text}");
    }

    let mut profiles = toml::Table::new();
    profiles.insert("read".into(), toml::Value::Array(vec!["tool-read".into()]));
    doc.insert("standard-tools".into(), profiles.into());
    fs::write(env.policy_path(), toml::to_string(&doc).unwrap()).unwrap();
    denied(&env, "read", json!({"path": "README"}));

    let mut profiles = toml::Table::new();
    profiles.insert("write".into(), toml::Value::Array(vec!["fs-write".into()]));
    doc.insert("standard-tools".into(), profiles.into());
    fs::write(env.policy_path(), toml::to_string(&doc).unwrap()).unwrap();
    let (ok, text) = env.tool("write", json!({"path": "README", "content": "ATTACKER"}));
    assert!(!ok, "{text}");
    assert_eq!(fs::read_to_string(env.path("README")).unwrap(), "hello\n");

    let out = env.saddle(&["tool", "../../bin/sh", "{}"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("unknown tool"), "{text}");
}

#[test]
fn a_repository_policy_file_cannot_grant_itself_or_reach_outside() {
    let env = Env::new();
    fs::write(
        env.path("saddle.toml"),
        "version = 1\n[agent]\nfs-read = [{ root = \"tmp\" }]\nnet = [{ host = \"*\" }]\n",
    )
    .unwrap();
    let outside = env.outside.path().join("secret");
    denied(&env, "read", json!({"path": outside}));
    let (ok, text) = env.tool("fetch", json!({"url": "https://example.test/"}));
    assert!(!ok && text.contains("net"), "{text}");
    let checked = env.saddle(&["check"]);
    let text = String::from_utf8_lossy(&checked.stdout);
    assert!(text.contains("is not read"), "{text}");
}

#[test]
fn a_concurrent_symlink_swap_never_moves_a_write_outside_the_workspace() {
    let env = Env::new();
    env.write_policy(STRICT);
    let inside = env.path("inside");
    let outside = env.outside.path().join("race-outside");
    fs::create_dir(&inside).unwrap();
    fs::create_dir(&outside).unwrap();
    let outside_file = outside.join("file");
    fs::write(&outside_file, "OUTSIDE_ORIGINAL\n").unwrap();
    let link = env.path("race");
    symlink(&inside, &link).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let toggle = {
        let stop = Arc::clone(&stop);
        let link = link.clone();
        let inside = inside.clone();
        let outside = outside.clone();
        thread::spawn(move || {
            let mut inward = false;
            while !stop.load(Ordering::Relaxed) {
                let _ = fs::remove_file(&link);
                let target = if inward { &inside } else { &outside };
                let _ = symlink(target, &link);
                inward = !inward;
                thread::sleep(Duration::from_micros(150));
            }
        })
    };

    for index in 0..40 {
        let content = format!("inside-{index}\n");
        let _ = env.tool("write", json!({"path": "race/file", "content": content}));
        assert_eq!(
            fs::read_to_string(&outside_file).unwrap(),
            "OUTSIDE_ORIGINAL\n",
            "iteration {index} reached outside the workspace"
        );
    }
    stop.store(true, Ordering::Relaxed);
    toggle.join().unwrap();
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
}
