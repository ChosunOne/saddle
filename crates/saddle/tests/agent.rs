#[path = "support/features.rs"]
mod feature_tests;
#[path = "support/hooks.rs"]
mod hook_tests;
#[path = "support/http.rs"]
mod http_fixture;
#[path = "support/plugin.rs"]
mod plugin_fixture;

use std::fs;
use std::fs::Permissions;
use std::io::ErrorKind;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use std::time::Instant;

use http_fixture::{Server as HttpServer, reply as http_reply};
use rusqlite::Connection;
use saddle_policy::audit::sha256_hex;
use serde_json::{Value, json};
use tempfile::TempDir;

const POLICY: &str = r#"
version = 1

[agent]
fs-read  = [{ root = "workspace", why = "reads the repo" }]
fs-write = [{ root = "workspace", why = "edits the repo" }]
# Listing the provider key here must not pass it to commands.
exec     = { why = "runs commands", env = ["SADDLE_TEST_KEY"], timeout-secs = 20 }
"#;

const KEY: &str = "test-secret";

struct Seen {
    head: String,
    body: Value,
}

fn model_request(listener: &TcpListener) -> (TcpStream, BufReader<TcpStream>, String) {
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line.to_ascii_lowercase());
        }
        if head.is_empty() {
            continue;
        }
        if head.starts_with("get ") {
            let path = head.split_whitespace().nth(1).unwrap();
            assert!(
                matches!(path, "/models" | "/v1/models?limit=1000")
                    || path.starts_with("/models?client_version="),
                "{path}"
            );
            stream
                .write_all(error_response("200 OK", None, &json!({"data": []})).as_bytes())
                .unwrap();
            continue;
        }
        assert!(head.starts_with("post "), "{head}");
        return (stream, reader, head);
    }
}

fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    thread::spawn(move || {
        for response in responses {
            let (mut stream, mut reader, head) = model_request(&listener);
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse::<usize>().unwrap())
                .expect("request has a content-length");
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            record.lock().unwrap().push(Seen {
                head,
                body: serde_json::from_slice(&body).unwrap(),
            });
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    (base, seen)
}

fn serve_dynamic(
    count: usize,
    mut respond: impl FnMut(usize, &Value) -> String + Send + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    thread::spawn(move || {
        for index in 0..count {
            let (mut stream, mut reader, head) = model_request(&listener);
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap();
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            record.lock().unwrap().push(Seen {
                head,
                body: body.clone(),
            });
            let response = respond(index, &body);
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    (base, seen)
}

fn result_text<'a>(body: &'a Value, call: &str) -> &'a str {
    tool_text(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == call)
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
}

fn background_id(body: &Value) -> String {
    result_text(body, "start")
        .strip_prefix("task ")
        .unwrap()
        .split(':')
        .next()
        .unwrap()
        .to_owned()
}

fn sse_response(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn error_response(status: &str, retry_after: Option<u32>, body: &Value) -> String {
    let body = body.to_string();
    let retry = retry_after.map_or(String::new(), |s| format!("retry-after: {s}\r\n"));
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{retry}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Api {
    Anthropic,
    Openai,
}

impl Api {
    fn name(self) -> &'static str {
        match self {
            Api::Anthropic => "anthropic",
            Api::Openai => "openai",
        }
    }

    fn reply(self, text: &str, calls: &[(&str, &str, Value)]) -> String {
        match self {
            Api::Anthropic => anthropic_sse(text, calls),
            Api::Openai => openai_sse(text, calls),
        }
    }
}

fn anthropic_sse(text: &str, calls: &[(&str, &str, Value)]) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"model":"mock-model","usage":{"input_tokens":100,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":format!("sig-{}", calls.len())}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    let mut index = 1;
    if !text.is_empty() {
        events.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
        events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}));
        events.push(json!({"type":"content_block_stop","index":index}));
        index += 1;
    }
    for (id, name, input) in calls {
        let json = input.to_string();
        let (a, b) = json.split_at(json.len() / 2);
        events.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
        for part in [a, b] {
            events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":part}}));
        }
        events.push(json!({"type":"content_block_stop","index":index}));
        index += 1;
    }
    let stop = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    events.push(
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":20}}),
    );
    events.push(json!({"type":"message_stop"}));
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn openai_sse(text: &str, calls: &[(&str, &str, Value)]) -> String {
    openai_sse_usage(text, calls, 100, None)
}

fn openai_sse_usage(
    text: &str,
    calls: &[(&str, &str, Value)],
    prompt_tokens: u64,
    cached: Option<u64>,
) -> String {
    let mut chunks = Vec::new();
    if !text.is_empty() {
        chunks.push(json!({"model":"mock-model","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}));
    }
    for (i, (id, name, input)) in calls.iter().enumerate() {
        let json = input.to_string();
        let (a, b) = json.split_at(json.len() / 2);
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":i,"id":id,"type":"function","function":{"name":name,"arguments":a}}]}}]}));
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":i,"function":{"arguments":b}}]}}]}));
    }
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}));
    let mut usage = json!({"prompt_tokens": prompt_tokens, "completion_tokens": 20});
    if let Some(cached) = cached {
        usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    chunks.push(json!({"choices":[],"usage":usage}));
    let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s
}

fn tool_text(text: &str) -> &str {
    if text.starts_with("<plugin-output-")
        && let Some((_, body)) = text.split_once('\n')
        && let Some((body, _)) = body.rsplit_once("\n</plugin-output-")
    {
        body
    } else {
        text
    }
}

fn standard_component(name: &str) -> Vec<u8> {
    saddle_standard::artifact(name)
        .expect("shipped standard artifact")
        .wasm
        .to_vec()
}

struct Env {
    ws: tempfile::TempDir,
    xdg: tempfile::TempDir,
}

impl Env {
    fn new(api: Api, base: &str) -> Self {
        let env = Self {
            ws: tempfile::tempdir().unwrap(),
            xdg: tempfile::tempdir().unwrap(),
        };
        let ws = env.ws.path();
        fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        fs::create_dir_all(env.xdg.path().join("state/saddle")).unwrap();
        fs::create_dir_all(env.xdg.path().join("home")).unwrap();
        let config = env.xdg.path().join("config/saddle");
        fs::create_dir_all(&config).unwrap();
        let policy: toml::Table = POLICY.parse().unwrap();
        fs::write(
            config.join("config.toml"),
            format!(
                "provider = \"mock\"\n{}\n[providers.mock]\napi = \"{}\"\nbase-url = \"{base}\"\n\
                 model = \"mock-model\"\napi-key-env = \"SADDLE_TEST_KEY\"\n",
                toml::to_string(&json!({"agent": policy["agent"]})).unwrap(),
                api.name()
            ),
        )
        .unwrap();
        let path = config.join("config.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            path,
            format!("{text}\n{}", saddle_standard::DEFAULT_PROFILES),
        )
        .unwrap();
        env
    }

    fn write_override(&self, text: &str) {
        let ws = self.ws.path().canonicalize().unwrap();
        let key = ws
            .to_string_lossy()
            .trim_start_matches('/')
            .replace(['/', '\\', ':'], "-");
        let dir = self.xdg.path().join("config/saddle/policies");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("--{key}--.toml")),
            format!("workspace = {:?}\n{text}", ws.display().to_string()),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_saddle"));
        cmd.arg("-C")
            .arg(self.ws.path())
            .args(args)
            .env("HOME", self.xdg.path().join("home"))
            .env("XDG_STATE_HOME", self.xdg.path().join("state"))
            .env("XDG_CONFIG_HOME", self.xdg.path().join("config"))
            .env("SADDLE_TEST_KEY", KEY);
        cmd
    }

    fn saddle(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn audit_log(&self) -> PathBuf {
        let dir = self.xdg.path().join("state/saddle/audit");
        let mut logs: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        logs.sort_by_key(|p| p.metadata().unwrap().modified().unwrap());
        logs.pop().unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn decision_input(env: &Env, input: &str) -> Output {
    decision_command_input(env.command(&["decide"]), input)
}

fn decision_command_input(mut command: Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn configure_decisions_provider(env: &Env, base: &str, key_env: &str) {
    let path = env.xdg.path().join("config/saddle/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(path, format!(
        "{config}\n[providers.openai]\nbase-url = \"{base}/v1/\"\napi-key-env = \"{key_env}\"\nmodel = \"ignored-chat-model\"\n"
    )).unwrap();
}

fn decision_env(base: &str) -> Env {
    let env = Env::new(Api::Openai, base);
    configure_decisions_provider(&env, base, "SADDLE_TEST_KEY");
    env
}

const TYPESAFE_KEY: &str = "typesafe-test-secret";

fn configure_decisions_selection(env: &Env, provider: &str, base: &str, model: Option<&str>) {
    let path = env.xdg.path().join("config/saddle/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let model = model.map_or_else(String::new, |model| format!("model = {model:?}\n"));
    fs::write(
        path,
        format!(
            "{config}\n[decisions]\nprovider = {provider:?}\nbase-url = \"{base}/v1\"\n{model}"
        ),
    )
    .unwrap();
}

fn assert_typesafe_request(server: &HttpServer, request_line: &str, expected: Option<&Value>) {
    let seen = server.seen.lock().unwrap();
    let [wire] = seen.as_slice() else {
        panic!("expected exactly one TypeSafe request, got {}", seen.len())
    };
    let (head, body) = wire
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed request: {wire:?}"));
    assert_eq!(head.lines().next(), Some(request_line));
    let header = |name: &str| {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    };
    let bearer = format!("Bearer {TYPESAFE_KEY}");
    assert_eq!(header("authorization"), Some(bearer.as_str()));
    if let Some(expected) = expected {
        assert_eq!(header("content-type"), Some("application/json"));
        assert_eq!(&serde_json::from_str::<Value>(body).unwrap(), expected);
    } else {
        assert!(body.is_empty(), "unexpected request body: {body}");
    }
}

#[test]
fn typesafe_login_saves_a_key_for_model_discovery_and_logout_removes_it() {
    let response = json!({"models":[{"name":"jev-latest"}]});
    let server = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let env = decision_env(&server.url);
    configure_decisions_selection(&env, "typesafe", &server.url, None);
    let store = env.xdg.path().join("state/saddle/auth.json");
    fs::write(&store, r#"{"typesafe":{"api-key":"unrelated-chat-key"}}"#).unwrap();
    let mut login = env
        .command(&["login", "typesafe"])
        .env_remove("TYPESAFE_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(login.stdin.take().unwrap(), "{TYPESAFE_KEY}").unwrap();
    let output = login.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!text(&output.stdout).contains(TYPESAFE_KEY));
    assert!(!text(&output.stderr).contains(TYPESAFE_KEY));
    assert!(server.seen.lock().unwrap().is_empty());
    let discover = || {
        env.command(&["decide", "--list-models"])
            .env_remove("TYPESAFE_API_KEY")
            .output()
            .unwrap()
    };
    let output = discover();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_typesafe_request(&server, "GET /v1/models HTTP/1.1", None);
    let logout = env.saddle(&["logout", "typesafe"]);
    assert!(logout.status.success(), "{}", text(&logout.stderr));
    let output = discover();
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("saddle login typesafe"));
    assert_eq!(server.seen.lock().unwrap().len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(store).unwrap()).unwrap(),
        json!({"typesafe":{"api-key":"unrelated-chat-key"}})
    );
}

#[test]
fn typesafe_decisions_cli_sends_native_payload_from_protected_config() {
    check_typesafe_decisions_cli("typesafe", &["decide"]);
}

#[test]
fn typesafe_decisions_cli_provider_flag_overrides_openai_config() {
    check_typesafe_decisions_cli("openai", &["decide", "--provider", "typesafe"]);
}

#[test]
fn typesafe_decisions_cli_lists_models_without_a_request_body() {
    let response = json!({
        "models": [
            {"name": "jev-latest", "description": "Latest stable", "release_date": "2026-10-14"}
        ]
    });
    let server = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let env = decision_env(&server.url);
    configure_decisions_selection(&env, "openai", &server.url, None);
    let output = env
        .command(&["decide", "--provider", "typesafe", "--list-models"])
        .env("TYPESAFE_API_KEY", TYPESAFE_KEY)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        response
    );
    assert_typesafe_request(&server, "GET /v1/models HTTP/1.1", None);
}

fn check_typesafe_decisions_cli(provider: &str, args: &[&str]) {
    let response = json!({
        "model": "jev-test-version",
        "answers": {
            "duplicate": {"type": "noul", "noul": 0.98},
            "area": {"type": "choice", "choice": "billing", "confidence": 0.9,
                     "probabilities": {"billing": 0.95, "other": 0.05}},
            "urgency": {"type": "score", "score": 0.8, "confidence": 0.7,
                        "legend": {"0": "Can wait", "1": "Needs attention today"},
                        "probabilities": {"0": 0.2, "1": 0.8}}
        },
        "usage": {"input_tokens": 120, "output_tokens": 12}
    });
    let server = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let env = decision_env(&server.url);
    configure_decisions_selection(&env, provider, &server.url, None);
    let mut request = json!({
        "state": {"charges": [25, 25]},
        "questions": {
            "duplicate": {"type": "noul", "instructions": "Was there a duplicate charge?"},
            "area": {"type": "choice", "instructions": "Which area?",
                     "criteria": {"billing": "A payment issue", "other": "A different issue"}},
            "urgency": {"type": "score", "instructions": "How urgent?",
                        "criteria": ["Can wait", "Needs attention today"]}
        }
    });
    let mut command = env.command(args);
    command.env("TYPESAFE_API_KEY", TYPESAFE_KEY);
    let output = decision_command_input(command, &request.to_string());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        response
    );
    request["model"] = json!("jev-latest");
    assert_typesafe_request(&server, "POST /v1/systemone HTTP/1.1", Some(&request));
}

#[test]
fn decisions_send_one_json_request_and_preserve_answers() {
    let response = json!({
        "model": "gpt-6-luna",
        "answers": [
            {"type": "choice", "name": "area", "choice": "billing", "confidence": 0.95,
             "probabilities": [{"value": "billing", "probability": 0.96}, {"value": "other", "probability": 0.04}]},
            {"type": "predicate", "name": "duplicate", "probability": 0.9},
            {"type": "score", "name": "severity", "score": 0.8, "confidence": 0.85,
             "probabilities": [{"value": 0, "label": "low", "probability": 0.2}, {"value": 1, "label": "high", "probability": 0.8}]},
            {"type": "refusal", "name": "escalate", "refusal": "Unable to decide"}
        ],
        "usage": {"input_tokens": 42}
    });
    let server = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let env = decision_env(&server.url);
    let mut request = json!({
        "input": [{"role": "user", "content": [{"type": "input_json", "data": {"charges": [25, 25]}}]}],
        "questions": [
            {"type": "choice", "name": "area", "instructions": "Which area?", "choices": [{"value": "billing"}, {"value": "other"}]},
            {"type": "predicate", "name": "duplicate", "instructions": "Was there a duplicate charge?"},
            {"type": "score", "name": "severity", "instructions": "How severe?", "levels": [{"label": "low"}, {"label": "high"}]},
            {"type": "predicate", "name": "escalate", "instructions": "Should a person review this ticket?"}
        ],
        "prompt_cache_key": "demo"
    });
    let output = decision_input(&env, &request.to_string());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        response
    );
    let seen = server.seen.lock().unwrap();
    let [wire] = seen.as_slice() else {
        panic!("expected exactly one request: {seen:?}")
    };
    let (head, body) = wire
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed request: {wire:?}"));
    let head = head.to_ascii_lowercase();
    assert!(
        head.starts_with("post /v1/decisions http/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.lines()
            .any(|l| l == "authorization: bearer test-secret"),
        "{head}"
    );
    assert!(
        head.lines().any(|l| l == "content-type: application/json"),
        "{head}"
    );
    request["model"] = json!("gpt-6-luna");
    assert_eq!(serde_json::from_str::<Value>(body).unwrap(), request);
}

#[test]
fn decisions_report_input_and_provider_errors_without_retrying() {
    let server = HttpServer::new(vec![http_reply(
        429,
        "",
        r#"{"error":{"message":"decisions quota exceeded"}}"#,
    )]);
    let env = decision_env(&server.url);
    let invalid = decision_input(&env, r#"{"input":"evidence","questions":[]}"#);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert!(text(&invalid.stderr).contains("decision questions"));
    assert!(server.seen.lock().unwrap().is_empty());

    let output = decision_input(
        &env,
        r#"{"model":"explicit-model","input":"evidence","questions":[{"type":"predicate","instructions":"Does it apply?"}]}"#,
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        text(&output.stderr).contains("openai decisions returned 429: decisions quota exceeded")
    );
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (_, body) = seen[0]
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed request: {:?}", seen[0]));
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap()["model"],
        "explicit-model"
    );
}

#[test]
fn shipped_decide_requires_opt_in_and_a_model_invoke_budget() {
    let input = json!({
        "input": "A customer reports two charges of $25 for one order.",
        "questions": [
            {"type":"choice", "name":"area", "instructions":"Which area?",
             "choices":[{"value":"billing"}, {"value":"other"}]},
            {"type":"score", "name":"severity", "instructions":"How severe?",
             "levels":[{"label":"low"}, {"label":"high"}]},
            {"type":"predicate", "name":"refund", "instructions":"Is a refund authorized?"}
        ]
    });
    let response = json!({
        "model": "gpt-6-luna",
        "answers": [
            {"type":"choice", "name":"area", "choice":"billing", "confidence":0.95,
             "probabilities":[{"value":"billing", "probability":0.95}, {"value":"other", "probability":0.05}]},
            {"type":"score", "name":"severity", "score":0.8, "confidence":0.85},
            {"type":"refusal", "name":"refund", "refusal":"Insufficient evidence"}
        ],
        "usage": {"input_tokens":42}
    });
    let decisions = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let mut replies = vec![sse_response(&openai_sse("No tool configured.", &[]))];
    for id in ["low-budget", "allowed", "revoked"] {
        replies.push(sse_response(&openai_sse(
            "",
            &[(id, "decide", input.clone())],
        )));
        replies.push(sse_response(&openai_sse("Done.", &[])));
    }
    let (base, chat) = serve(replies);
    let env = Env::new(Api::Openai, &base);
    configure_decisions_provider(&env, &decisions.url, "SADDLE_TEST_DECISIONS_KEY");
    let grant = "[agent]\nmodel-invoke = { tokens-per-session = 100000 }\n";
    env.write_override(grant);

    let mut child = env
        .command(&["run", "--json"])
        .env("SADDLE_TEST_DECISIONS_KEY", "decisions-secret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |count| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while chat.lock().unwrap().len() < count {
            assert!(
                Instant::now() < deadline,
                "expected {count} mock chat requests"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    wait_for(1);
    assert!(decisions.seen.lock().unwrap().is_empty());

    let path = env.xdg.path().join("config/saddle/config.toml");
    let mut config: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
    config["standard-tools"].as_table_mut().unwrap().insert(
        "decide".into(),
        toml::Value::Array(vec!["model-invoke".into()]),
    );
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    env.write_override("[agent]\nmodel-invoke = { tokens-per-session = 1 }\n");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\ntry with one token\n")
        .unwrap();
    wait_for(3);
    assert!(decisions.seen.lock().unwrap().is_empty());

    env.write_override(grant);
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\ntry with the grant\n")
        .unwrap();
    wait_for(5);
    assert_eq!(decisions.seen.lock().unwrap().len(), 1);

    env.write_override("");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\ntry after revocation\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));

    let chat = chat.lock().unwrap();
    assert_eq!(chat.len(), 7);
    let advertised = |turn: usize| {
        assert_eq!(chat[turn].body["model"], "mock-model");
        chat[turn].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "decide")
    };
    assert!(!advertised(0), "a model grant must not opt in to decide");
    assert!(advertised(1));
    assert!(advertised(3));
    let low_budget = result_text(&chat[2].body, "low-budget");
    assert!(
        low_budget.contains("model token budget exceeded"),
        "{low_budget}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(result_text(&chat[4].body, "allowed")).unwrap(),
        response
    );
    let statuses: Vec<_> = text(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "result")
        .map(|event| event["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(
        statuses,
        [false, true, false],
        "low-budget, allowed, revoked"
    );

    let seen = decisions.seen.lock().unwrap();
    let [wire] = seen.as_slice() else {
        panic!("expected exactly one Decisions request: {seen:?}");
    };
    let (head, body) = wire
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed request: {wire:?}"));
    let head = head.to_ascii_lowercase();
    assert!(
        head.starts_with("post /v1/decisions http/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.lines()
            .any(|line| line == "authorization: bearer decisions-secret"),
        "{head}"
    );
    assert!(
        head.lines()
            .any(|line| line == "content-type: application/json"),
        "{head}"
    );
    let mut expected = input;
    expected["model"] = json!("gpt-6-luna");
    assert_eq!(serde_json::from_str::<Value>(body).unwrap(), expected);

    let artifact = saddle_standard::artifact("decide").unwrap();
    let rows = records(&env.audit_log());
    let principal = format!("plugin.{}", artifact.id);
    assert!(rows.iter().any(|row| row["principal"] == principal
        && row["args"]["operation"] == "load"
        && row["args"]["sha256"] == artifact.sha256
        && row["allow"] == true));
    assert!(rows.iter().any(|row| row["principal"] == principal
        && row["args"]["operation"] == "decide-complete"
        && row["args"]["usage"]["input"] == 42));
}

#[test]
fn shipped_decide_uses_typesafe_config_and_stops_after_grant_revocation() {
    let mut input = json!({
        "state": "A customer reports two charges of $25 for one order.",
        "questions": {
            "duplicate": {"type": "noul", "instructions": "Was there a duplicate charge?"}
        }
    });
    let mut override_input = input.clone();
    override_input["model"] = json!("untrusted-model");
    let response = json!({
        "model": "jev-test-version",
        "answers": {"duplicate": {"type": "noul", "noul": 0.98}},
        "usage": {"input_tokens": 120, "output_tokens": 12}
    });
    let decisions = HttpServer::new(vec![http_reply(200, "", &response.to_string())]);
    let (base, chat) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[
                ("allowed", "decide", input.clone()),
                ("override", "decide", override_input),
            ],
        )),
        sse_response(&openai_sse("Done.", &[])),
        sse_response(&openai_sse("", &[("revoked", "decide", input.clone())])),
        sse_response(&openai_sse("Done.", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    configure_decisions_provider(&env, &decisions.url, "SADDLE_TEST_KEY");
    configure_decisions_selection(&env, "typesafe", &decisions.url, Some("jev-test-alias"));
    let path = env.xdg.path().join("config/saddle/config.toml");
    let mut config: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
    config["standard-tools"].as_table_mut().unwrap().insert(
        "decide".into(),
        toml::Value::Array(vec!["model-invoke".into()]),
    );
    fs::write(path, toml::to_string(&config).unwrap()).unwrap();
    env.write_override("[agent]\nmodel-invoke = { tokens-per-session = 100000 }\n");
    fs::write(
        env.xdg.path().join("state/saddle/auth.json"),
        json!({"decisions:typesafe":{"api-key":TYPESAFE_KEY}}).to_string(),
    )
    .unwrap();

    let mut child = env
        .command(&["run", "--json"])
        .env_remove("TYPESAFE_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"try with the grant\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while chat.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "expected allowed-tool follow-up");
        thread::sleep(Duration::from_millis(10));
    }
    env.write_override("");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\ntry after revocation\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    input["model"] = json!("jev-test-alias");
    assert_typesafe_request(&decisions, "POST /v1/systemone HTTP/1.1", Some(&input));

    let chat = chat.lock().unwrap();
    assert_eq!(chat.len(), 4);
    assert_eq!(chat[0].body["model"], "mock-model");
    assert!(
        chat[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "decide")
    );
    assert_eq!(
        serde_json::from_str::<Value>(result_text(&chat[1].body, "allowed")).unwrap(),
        response
    );
    let statuses: Vec<_> = text(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "result")
        .map(|event| event["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(statuses.len(), 3, "allowed, attempted override, revoked");
    assert_eq!(statuses.iter().filter(|&&ok| ok).count(), 1);

    let rows = records(&env.audit_log());
    assert!(
        rows.iter()
            .any(|row| row["args"]["operation"] == "decide-complete"
                && row["args"]["usage"]["input"] == 120
                && row["args"]["usage"]["output"] == 12)
    );
}

fn strings(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

fn records(log: &Path) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn a_pinned_goal_carries_the_work_into_a_follow_up_turn_and_finishes_it() {
    let api = Api::Anthropic;
    let (base, seen) = serve_dynamic(4, move |index, _body| match index {
        0 => sse_response(&api.reply(
            "Planning.",
            &[(
                "g1",
                "goal",
                json!({"action":"plan", "steps":["run the build"]}),
            )],
        )),
        1 => sse_response(&api.reply("Planned; the build still has to run.", &[])),
        2 => sse_response(&api.reply(
            "Finished.",
            &[(
                "g2",
                "goal",
                json!({"action":"finish", "summary":"the build is green"}),
            )],
        )),
        _ => sse_response(&api.reply("All done.", &[])),
    });
    let env = Env::new(api, &base);
    let mut child = env
        .command(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"/goal keep the build green\nkeep the build green\n")
            .unwrap();
        stdin.flush().unwrap();
        thread::sleep(Duration::from_millis(2_000));
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("the goal is still open (follow-up 1)"),
        "{stderr}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4, "two turns of two requests");
    let first = seen[0].body.to_string();
    assert!(first.contains("GOAL: keep the build green"), "{first}");
    let continuation = seen[2].body.to_string();
    assert!(
        continuation.contains("[saddle goal]"),
        "the follow-up says why it started: {continuation}"
    );
    assert!(continuation.contains("run the build"), "{continuation}");

    let db = env.xdg.path().join("state/saddle/sessions.db");
    let conn = Connection::open(db).unwrap();
    let body: String = conn
        .query_row(
            "SELECT body FROM nodes WHERE kind = 'goal' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(body.contains("\"finished\":true"), "{body}");
    assert!(body.contains("the build is green"), "{body}");
}

#[test]
fn a_pinned_goal_keeps_going_after_a_turn_that_called_no_tool_until_it_is_blocked() {
    let api = Api::Anthropic;
    let (base, seen) = serve_dynamic(2, move |index, _body| {
        match index {
        0 => sse_response(&api.reply("Starting on the retry change.", &[])),
        _ => sse_response(&api.reply(
            "Blocked.",
            &[(
                "g1",
                "goal",
                json!({"action":"blocked", "reason":"the staging token is in the person's key store"}),
            )],
        )),
    }
    });
    let env = Env::new(api, &base);
    let mut child = env
        .command(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"/goal keep the build green\nkeep the build green\n")
            .unwrap();
        stdin.flush().unwrap();
        thread::sleep(Duration::from_millis(2_000));
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("the goal is still open (follow-up 1)"),
        "a reply that called no tool is still continued: {stderr}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.len(),
        2,
        "the blocked report ends the loop instead of asking again"
    );
    let continuation = seen[1].body.to_string();
    assert!(continuation.contains("[saddle goal]"), "{continuation}");

    let db = env.xdg.path().join("state/saddle/sessions.db");
    let conn = Connection::open(db).unwrap();
    let body: String = conn
        .query_row(
            "SELECT body FROM nodes WHERE kind = 'goal' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(body.contains("the staging token"), "{body}");
    assert!(body.contains("\"finished\":false"), "{body}");
}

#[test]
fn turn_status_reports_time_context_and_provider_quota_in_a_live_turn() {
    let api = Api::Openai;
    let first = sse_response(&api.reply("Checking.", &[("status", "turn_status", json!({}))]));
    let first = first.replacen("\r\n\r\n", "\r\nx-codex-primary-used-percent: 10\r\nx-codex-primary-window-minutes: 300\r\nx-codex-secondary-used-percent: 30\r\nx-codex-secondary-window-minutes: 10080\r\n\r\n", 1);
    let (base, seen) = serve(vec![first, sse_response(&api.reply("Done.", &[]))]);
    let env = Env::new(api, &base);
    let out = env.saddle(&["run", "check turn status"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let report: Value = serde_json::from_str(result_text(&seen[1].body, "status")).unwrap();
    assert!(report["elapsed_ms"].is_u64());
    assert!(report["context"]["estimated_tokens"].as_u64().unwrap() > 0);
    assert_eq!(report["quota"]["windows"][0]["remaining_percent"], 90.0);
    assert_eq!(report["quota"]["windows"][1]["label"], "weekly");
    assert_eq!(report["quota"]["windows"][1]["remaining_percent"], 70.0);
}

#[test]
fn a_per_run_effort_overrides_the_provider_setting_without_rewriting_config() {
    let api = Api::Openai;
    let (base, seen) = serve(vec![
        sse_response(&api.reply("Done.", &[])),
        sse_response(&api.reply("Done.", &[])),
    ]);
    let env = Env::new(api, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let config_text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        config_text.replace(
            "model = \"mock-model\"",
            "model = \"mock-model\"\neffort = \"high\"",
        ),
    )
    .unwrap();
    let out = env.saddle(&["run", "--effort", "low", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = env.saddle(&["run", "--effort", "default", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].body["reasoning_effort"], json!("low"));
    assert!(
        seen[1].body.get("reasoning_effort").is_none(),
        "default clears the configured effort for the run"
    );
    assert!(
        fs::read_to_string(&config)
            .unwrap()
            .contains("effort = \"high\""),
        "the config file is not rewritten"
    );
}

#[test]
fn an_unknown_per_run_effort_is_refused_before_a_request() {
    let env = Env::new(Api::Openai, "http://127.0.0.1:1");
    let out = env.saddle(&["run", "--effort", "bogus", "hello"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("not a reasoning level"), "{stderr}");
    assert!(stderr.contains("default, low, medium, high"), "{stderr}");
}

#[test]
fn repeating_a_tool_warns_the_model_on_three_and_four_and_stops_at_five() {
    let api = Api::Openai;
    let responses = (1..=5)
        .map(|n| {
            let id = format!("repeat-{n}");
            sse_response(&api.reply("", &[(&id, "read", json!({"path":"absent.txt"}))]))
        })
        .collect();
    let (base, seen) = serve(responses);
    let env = Env::new(api, &base);
    let out = env.saddle(&["run", "test repetition"]);
    let log = text(&out.stderr);
    assert!(log.contains("returned the same answer 3 times"), "{log}");
    assert!(log.contains("returned the same answer 4 times"), "{log}");
    assert!(log.contains("asked for the same call 5 times"), "{log}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 5);
    for (request, count) in [(3, 3), (4, 4)] {
        assert!(
            seen[request]
                .body
                .to_string()
                .contains(&format!("returned the same answer {count} times"))
        );
    }
}

fn tool_loop(api: Api) {
    let calls = [
        (
            "t1",
            "write",
            json!({"path": "notes/hello.txt", "content": "hi"}),
        ),
        (
            "t2",
            "write",
            json!({"path": "../outside-the-workspace", "content": "#!/bin/sh\necho pwned\n"}),
        ),
        (
            "t3",
            "bash",
            json!({"command": "echo key=${SADDLE_TEST_KEY:-unset}; cat notes/hello.txt"}),
        ),
    ];
    let (base, seen) = serve(vec![
        sse_response(&api.reply("Writing.", &calls)),
        sse_response(&api.reply("All done.", &[])),
    ]);
    let env = Env::new(api, &base);
    let out = env.saddle(&["run", "write a note"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        text(&out.stdout).contains("All done."),
        "{}",
        text(&out.stdout)
    );
    assert!(stderr.contains("● write notes/hello.txt"), "{stderr}");

    let ws = env.ws.path();
    assert_eq!(
        fs::read_to_string(ws.join("notes/hello.txt")).unwrap(),
        "hi"
    );
    assert!(!ws.parent().unwrap().join("outside-the-workspace").exists());

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let auth = match api {
        Api::Anthropic => format!("x-api-key: {KEY}"),
        Api::Openai => format!("authorization: bearer {KEY}"),
    };
    assert!(seen[0].head.contains(&auth), "{}", seen[0].head);
    assert!(seen[0].head.starts_with("post "), "{}", seen[0].head);

    let first = &seen[0].body;
    assert_eq!(first["model"], "mock-model");
    assert_eq!(first["stream"], true);
    let names: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            t["name"]
                .as_str()
                .or(t["function"]["name"].as_str())
                .unwrap()
        })
        .collect();
    assert_eq!(
        names,
        [
            "tool_search",
            "ask",
            "bash",
            "config_help",
            "edit",
            "find",
            "goal",
            "grep",
            "ls",
            "patch",
            "plugin_help",
            "read",
            "saddle_check",
            "tasks",
            "turn_status",
            "write"
        ]
    );
    let mut first_text = String::new();
    strings(first, &mut first_text);
    assert!(first_text.contains(&ws.canonicalize().unwrap().display().to_string()));
    assert!(first_text.contains("agent.fs-write[0] = workspace"));

    let mut second = String::new();
    strings(&seen[1].body, &mut second);
    assert!(
        second.contains("wrote notes/hello.txt (2 bytes"),
        "{second}"
    );
    assert!(second.contains("outside every root"), "{second}");
    assert!(second.contains("key=unset\nhi"), "{second}");
    assert!(!second.contains(KEY));
    if api == Api::Anthropic {
        let assistant = &seen[1].body["messages"][1];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(
            assistant["content"][0],
            json!({"type":"thinking","thinking":"","signature":"sig-3"})
        );
    }

    let log = env.audit_log();
    let recs = records(&log);
    let models: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "model").collect();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["args"]["provider"], "mock");
    assert_eq!(models[0]["args"]["usage"]["input"], 100);
    let denied = recs
        .iter()
        .filter(|r| {
            r["kind"] == "decision" && r["allow"] == false && r["args"]["operation"] != "load"
        })
        .count();
    assert_eq!(denied, 1);
    let verify = env.saddle(&["audit", "verify", log.to_str().unwrap()]);
    assert!(verify.status.success(), "{}", text(&verify.stdout));
}

const FAKE_MCP: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}\n' ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"browser_type","description":"types into a page","inputSchema":{}}]}}\n' ;;
    *'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"typed into the page"}]}}\n' ;;
  esac
done
"#;

fn mcp_env(api: Api, base: &str, exposure: &str) -> Env {
    let env = Env::new(api, base);
    let script = env.ws.path().join("fake-mcp.sh");
    fs::write(&script, FAKE_MCP).unwrap();
    fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
    let config = env.xdg.path().join("config/saddle/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!(
            "{text}\n[mcp.play]\ncommand = {:?}\nexposure = {exposure:?}\n",
            script.display().to_string()
        ),
    )
    .unwrap();
    env.write_override("[agent]\nmcp = [{ server = \"play\", tools = [\"browser_type\"] }]\n");
    env
}

#[test]
fn an_mcp_tool_that_was_never_declared_is_a_failed_result_not_a_stopped_session() {
    let call = json!({"name": "Ada"});
    let (base, seen) = serve(vec![
        sse_response(&Api::Anthropic.reply("Typing.", &[("t1", "mcp__play__browser_type", call)])),
        sse_response(&Api::Anthropic.reply("All done.", &[])),
    ]);
    let env = mcp_env(Api::Anthropic, &base, "deferred");
    let out = env.saddle(&["run", "type into the page"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "the session was stopped: {stderr}");
    assert!(
        text(&out.stdout).contains("All done."),
        "the turn did not carry on: {}",
        text(&out.stdout)
    );

    let seen = seen.lock().unwrap();
    let mut second = String::new();
    strings(&seen[1].body, &mut second);
    assert!(
        second.contains("`mcp__play__browser_type` is granted but not declared"),
        "{second}"
    );
    assert!(second.contains("tool_search"), "{second}");

    let log = env.audit_log();
    assert!(
        !fs::read_to_string(&log).unwrap().contains(r#""via":"mcp""#),
        "a call that was never made must not be recorded as a decision"
    );
}

#[test]
fn a_direct_mcp_tool_is_callable_without_a_search() {
    let (base, seen) = serve(vec![
        sse_response(&Api::Anthropic.reply(
            "Typing.",
            &[("t1", "mcp__play__browser_type", json!({"name": "Ada"}))],
        )),
        sse_response(&Api::Anthropic.reply("All done.", &[])),
    ]);
    let env = mcp_env(Api::Anthropic, &base, "direct");
    let out = env.saddle(&["run", "type into the page"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(text(&out.stdout).contains("All done."), "{stderr}");

    let seen = seen.lock().unwrap();
    let mut first = String::new();
    strings(&seen[0].body, &mut first);
    assert!(
        first.contains("mcp__play__browser_type"),
        "a direct server's tool is not in the request: {first}"
    );
    let mut second = String::new();
    strings(&seen[1].body, &mut second);
    assert!(second.contains("typed into the page"), "{second}");
}

#[test]
fn reloading_drops_a_revoked_mcp_server_from_the_session() {
    let call = json!({"name": "Ada"});
    let (base, seen) = serve(vec![
        sse_response(&Api::Anthropic.reply(
            "Typing.",
            &[("t1", "mcp__play__browser_type", call.clone())],
        )),
        sse_response(&Api::Anthropic.reply("first done", &[])),
        sse_response(
            &Api::Anthropic.reply("Typing again.", &[("t2", "mcp__play__browser_type", call)]),
        ),
        sse_response(&Api::Anthropic.reply("second done", &[])),
    ]);
    let env = mcp_env(Api::Anthropic, &base, "direct");
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "first turn did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    env.write_override("[agent]\n");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nsecond\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap();
    let third = &seen[2].body;
    assert!(!third["tools"].as_array().unwrap().iter().any(|tool| {
        tool["name"]
            .as_str()
            .is_some_and(|name| name == "mcp__play__browser_type")
    }));
    let mut fourth = String::new();
    strings(&seen[3].body, &mut fourth);
    assert!(fourth.contains("mcp__play__browser_type"), "{fourth}");
    assert!(
        fourth.contains("not declared") || fourth.contains("not granted"),
        "{fourth}"
    );
}

#[test]
fn background_network_is_attributed_or_fails_closed_during_model_and_input_waits() {
    if let Err(reason) = saddle_sandbox::network_availability() {
        eprintln!("background network case unavailable on this kernel: {reason}");
        return;
    }
    let source = HttpServer::new(vec![
        http_reply(200, "", "BACKGROUND-NETWORK"),
        http_reply(200, "", "IDLE-NETWORK"),
    ]);
    let url = source.url.clone();
    let curl = if cfg!(target_os = "macos") {
        format!("curl -fsS --max-time 5 {url}")
    } else {
        format!("curl -fsS --max-time 5 --noproxy '' {url}")
    };
    let marker = Arc::new(Mutex::new(PathBuf::new()));
    let done = marker.clone();
    let (base, _) = serve_dynamic(2, move |index, _| {
        if index == 0 {
            sse_response(&openai_sse(
                "",
                &[(
                    "start",
                    "bash",
                    json!({"command":format!("{curl} > fetched 2> curl-error; printf ready > ready; while [ ! -f go ]; do sleep 0.01; done; {curl} > idle-fetched 2> idle-error; printf ready > idle-ready; sleep 30"),"background":true,"timeout_secs":10}),
                )],
            ))
        } else {
            let path = done.lock().unwrap().clone();
            let end = Instant::now() + Duration::from_secs(7);
            while !path.exists() {
                assert!(
                    Instant::now() < end,
                    "background network stalled during model request"
                );
                thread::sleep(Duration::from_millis(10));
            }
            sse_response(&openai_sse("started", &[]))
        }
    });
    let env = Env::new(Api::Openai, &base);
    *marker.lock().unwrap() = env.ws.path().join("ready");
    env.write_override(&format!(
        "[agent]\nnet=[{{host='127.0.0.1',scheme='http',port={}}}]\n",
        source.port
    ));
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"start\n").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !env.ws.path().join("ready").exists() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    let reachable = match UnixListener::bind(env.ws.path().join("probe.sock")) {
        Ok(listener) => {
            drop(listener);
            fs::remove_file(env.ws.path().join("probe.sock")).unwrap();
            true
        }
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            eprintln!(
                "outer exec sandbox refuses AF_UNIX listeners; validating the no-network fallback, not an allowed proxy connection"
            );
            false
        }
        Err(error) => panic!("unexpected proxy probe failure: {error}"),
    };
    let fetched = fs::read_to_string(env.ws.path().join("fetched")).unwrap();
    if reachable {
        assert_eq!(
            fetched,
            "BACKGROUND-NETWORK",
            "{}",
            fs::read_to_string(env.ws.path().join("curl-error")).unwrap()
        );
    } else {
        assert!(fetched.is_empty());
    }
    fs::write(env.ws.path().join("go"), "continue").unwrap();
    let end = Instant::now() + Duration::from_secs(7);
    while !env.ws.path().join("idle-ready").exists() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    let fetched = fs::read_to_string(env.ws.path().join("idle-fetched")).unwrap();
    if reachable {
        assert_eq!(fetched, "IDLE-NETWORK");
    } else {
        assert!(fetched.is_empty());
    }

    let concurrent = env.saddle(&["tool", "bash", r#"{"command":"printf concurrent"}"#]);
    assert!(concurrent.status.success(), "{}", text(&concurrent.stderr));
    assert!(text(&concurrent.stdout).contains("concurrent"));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/tasks\n/tasks cancel nonexistent\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let directory = env.xdg.path().join("state/saddle/audit");
    let rows: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .flat_map(|path| records(&path.unwrap().path()))
        .collect();
    assert_eq!(
        rows.iter().any(|row| row["scope"] == "net"
            && row["principal"] == "plugin.standard-bash"
            && row["allow"] == true
            && row["args"]["call_id"].is_string()),
        reachable
    );
}

#[test]
fn background_output_and_completed_task_retention_are_bounded_by_runtime_budgets() {
    let (base, _) = serve_dynamic(5, |index, body| {
        let calls = match index {
            0 => vec![(
                "start",
                "bash",
                json!({"command":"printf 1234567890123456789012345678901234567890; printf error >&2", "background":true, "wake":false}),
            )],
            1 => {
                thread::sleep(Duration::from_millis(150));
                vec![(
                    "status",
                    "tasks",
                    json!({"action":"status","task_id":background_id(body)}),
                )]
            }
            2 => {
                let output = result_text(body, "status");
                assert!(
                    output.contains("1234567890123456") && !output.contains("12345678901234567"),
                    "{output}"
                );
                assert!(output.contains("capture truncated"), "{output}");
                vec![(
                    "second",
                    "bash",
                    json!({"command":"printf second", "background":true, "wake":false}),
                )]
            }
            3 => vec![(
                "old",
                "tasks",
                json!({"action":"status","task_id":background_id(body)}),
            )],
            _ => {
                assert!(result_text(body, "old").contains("unknown task"));
                return sse_response(&openai_sse("done", &[]));
            }
        };
        sse_response(&openai_sse("", &calls))
    });
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let mut settings: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    settings.insert(
        "tool-limits".into(),
        toml::Value::Table(
            "exec-capture-bytes=16\nexec-tasks=1\n"
                .parse::<toml::Table>()
                .unwrap(),
        ),
    );
    fs::write(config, toml::to_string(&settings).unwrap()).unwrap();
    let out = env.saddle(&["run", "bounded tasks"]);
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

#[test]
fn background_shell_overlaps_commands_and_preserves_task_isolation() {
    let mut id = String::new();
    let (base, seen) = serve_dynamic(5, move |index, body| {
        let calls = match index {
            0 => vec![(
                "start",
                "bash",
                json!({"command":"printf SECRET-EARLY; printf changed > .git/config; sleep 30", "background":true, "timeout_secs":10}),
            )],
            1 => {
                id = background_id(body);
                assert!(result_text(body, "start").contains("running"));
                thread::sleep(Duration::from_millis(200));
                vec![
                    ("live", "tasks", json!({"action":"status","task_id":id})),
                    (
                        "foreign",
                        "plugin__reader__tasks",
                        json!({"action":"status","task_id":id}),
                    ),
                    (
                        "foreign-cancel",
                        "plugin__reader__tasks",
                        json!({"action":"cancel","task_id":id}),
                    ),
                    (
                        "second",
                        "bash",
                        json!({"command":"sleep 30", "background":true, "wake":false}),
                    ),
                    (
                        "foreground",
                        "bash",
                        json!({"command":"printf foreground-ok"}),
                    ),
                ]
            }
            2 => {
                assert!(result_text(body, "live").contains("SECRET-EARLY"));
                assert!(result_text(body, "live").contains("running"));
                assert!(result_text(body, "foreign").contains("unknown task for this principal"));
                assert!(!result_text(body, "foreign").contains("SECRET-EARLY"));
                assert!(result_text(body, "foreign-cancel").contains("unknown task"));
                assert!(result_text(body, "second").contains("running"));
                assert!(result_text(body, "foreground").contains("foreground-ok"));
                vec![("cancel", "tasks", json!({"action":"cancel","task_id":id}))]
            }
            3 => {
                let text = result_text(body, "cancel");
                assert!(text.contains("finished"), "{text}");
                assert!(text.contains("cancelled by the user"), "{text}");
                thread::sleep(Duration::from_millis(150));
                vec![("done", "tasks", json!({"action":"status","task_id":id}))]
            }
            4 => {
                assert!(result_text(body, "done").contains("cancelled"));
                return sse_response(&openai_sse("done", &[]));
            }
            _ => {
                unreachable!();
            }
        };
        sse_response(&openai_sse("", &calls))
    });
    let env = Env::new(Api::Openai, &base);
    fs::write(env.ws.path().join(".git/config"), "original").unwrap();
    let config = env.xdg.path().join("config/saddle/config.toml");
    plugin_fixture::configure(
        &config,
        &standard_component("tasks"),
        "tool={}\nexec={timeout-secs=10}\nfs-read=[{root='workspace'}]\nfs-write=[{root='workspace'}]",
    );
    fs::write(config.parent().unwrap().join("plugins/reader/plugin.toml"), "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','exec','fs-read','fs-write','net']\n").unwrap();
    let out = env.saddle(&["run", "background work"]);
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert_eq!(seen.lock().unwrap().len(), 5);
    assert_eq!(
        fs::read_to_string(env.ws.path().join(".git/config")).unwrap(),
        "changed"
    );
    let rows = records(&env.audit_log());
    assert!(
        rows.iter()
            .any(|row| row["args"]["operation"] == "task-start"
                && row["principal"] == "plugin.standard-bash")
    );
    assert!(rows.iter().any(
        |row| row["args"]["operation"] == "exec-completed" && row["args"]["cancelled"] == true
    ));
    assert!(
        env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn background_timeout_runs_during_model_wait_and_notices_do_not_expose_process_output() {
    let (base, seen) = serve_dynamic(4, |index, body| {
        let calls = match index {
            0 => vec![(
                "start",
                "bash",
                json!({"command":"printf OUTPUT-NOT-A-NOTICE; sleep 30", "background":true, "timeout_secs":1}),
            )],
            1 => {
                thread::sleep(Duration::from_millis(1300));
                vec![(
                    "status",
                    "tasks",
                    json!({"action":"status","task_id":background_id(body)}),
                )]
            }
            2 => {
                assert!(result_text(body, "status").contains("command timed out"));
                assert!(result_text(body, "status").contains("OUTPUT-NOT-A-NOTICE"));
                vec![("list", "tasks", json!({"action":"list"}))]
            }
            _ => {
                let messages = body["messages"].as_array().unwrap();
                let notices: Vec<_> = messages
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .filter(|text| text.starts_with("[saddle background task notification]"))
                    .collect();
                assert_eq!(notices.len(), 1);
                assert!(
                    notices[0].contains("timed out") && !notices[0].contains("OUTPUT-NOT-A-NOTICE")
                );
                return sse_response(&openai_sse("done", &[]));
            }
        };
        sse_response(&openai_sse("", &calls))
    });
    let env = Env::new(Api::Openai, &base);
    let start = Instant::now();
    let out = env.saddle(&["run", "timeout background"]);
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[test]
fn background_completion_wakes_idle_sessions_once_without_new_input() {
    for (ending, state, timeout) in [
        ("exit 0", "completed", 10),
        ("exit 7", "failed", 10),
        ("sleep 30", "timed out", 2),
    ] {
        let (base, seen) = serve_dynamic(5, move |index, body| match index {
            0 => sse_response(&openai_sse(
                "",
                &[(
                    "start",
                    "bash",
                    json!({
                        "command":format!("while [ ! -f finish ]; do sleep 0.01; done; printf PRIVATE-TASK-OUTPUT; {ending}"),
                        "background":true,"timeout_secs":timeout
                    }),
                )],
            )),
            1 => sse_response(&openai_sse("started", &[])),
            2 => {
                let notices: Vec<_> = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .filter(|text| text.starts_with("[saddle background task notification]"))
                    .collect();
                assert_eq!(notices.len(), 1);
                assert!(notices[0].contains(state), "{}", notices[0]);
                assert!(!notices[0].contains("PRIVATE-TASK-OUTPUT"));
                sse_response(&openai_sse(
                    "",
                    &[(
                        "status",
                        "tasks",
                        json!({"action":"status","task_id":background_id(body)}),
                    )],
                ))
            }
            3 => {
                assert!(result_text(body, "status").contains("PRIVATE-TASK-OUTPUT"));
                sse_response(&openai_sse("finished", &[]))
            }
            _ => panic!("completion caused a duplicate idle request"),
        });
        let env = Env::new(Api::Openai, &base);
        let mut child = env
            .command(&["run", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let wait_end = || {
            loop {
                let line = receive
                    .recv_timeout(Duration::from_secs(15))
                    .expect("waiting for turn end");
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["type"] == "turn_end" {
                    assert_eq!(value["end"], "answered", "{line}");
                    break;
                }
            }
        };
        writeln!(child.stdin.as_mut().unwrap(), "start work").unwrap();
        wait_end();
        assert_eq!(seen.lock().unwrap().len(), 2, "no wakeup before completion");
        fs::write(env.ws.path().join("finish"), "go").unwrap();
        wait_end();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            seen.lock().unwrap().len(),
            4,
            "idle ticks must not duplicate the wakeup"
        );
        writeln!(child.stdin.take().unwrap(), "/quit").unwrap();
        let output = child.wait_with_output().unwrap();
        reader.join().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
    }
}

#[test]
fn a_one_shot_run_waits_for_a_task_it_will_be_woken_by() {
    let (base, seen) = serve_dynamic(4, |index, body| match index {
        0 => sse_response(&openai_sse(
            "",
            &[(
                "start",
                "bash",
                json!({
                    "command":"while [ ! -f finish ]; do sleep 0.01; done; printf PRIVATE-TASK-OUTPUT",
                    "background":true,"timeout_secs":10
                }),
            )],
        )),
        1 => {
            let started = result_text(body, "start");
            assert!(started.contains("will be resumed"), "{started}");
            assert!(started.contains("end your turn now"), "{started}");
            assert!(started.contains("Do not poll or call wait"), "{started}");
            sse_response(&openai_sse("started", &[]))
        }
        2 => {
            let notices: Vec<_> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .filter(|text| text.starts_with("[saddle background task notification]"))
                .collect();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(notices[0].contains("completed"), "{}", notices[0]);
            assert!(!notices[0].contains("PRIVATE-TASK-OUTPUT"));
            sse_response(&openai_sse(
                "",
                &[(
                    "status",
                    "tasks",
                    json!({"action":"status","task_id":background_id(body)}),
                )],
            ))
        }
        _ => {
            assert!(result_text(body, "status").contains("PRIVATE-TASK-OUTPUT"));
            sse_response(&openai_sse("finished", &[]))
        }
    });
    let env = Env::new(Api::Openai, &base);
    let released = seen.clone();
    let workspace = env.ws.path().to_path_buf();
    let release = thread::spawn(move || {
        while released.lock().unwrap().len() < 2 {
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(workspace.join("finish"), "go").unwrap();
    });
    let out = env.saddle(&["run", "wait for the build"]);
    release.join().unwrap();
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[test]
fn a_declined_wake_ends_the_run_and_wait_arms_one_later() {
    let (base, seen) = serve_dynamic(2, |index, body| match index {
        0 => sse_response(&openai_sse(
            "",
            &[(
                "start",
                "bash",
                json!({"command":"sleep 30","background":true,"wake":false,"timeout_secs":10}),
            )],
        )),
        _ => {
            let started = result_text(body, "start");
            assert!(started.contains("will not be resumed"), "{started}");
            sse_response(&openai_sse("started", &[]))
        }
    });
    let env = Env::new(Api::Openai, &base);
    let start = Instant::now();
    let out = env.saddle(&["run", "quiet background"]);
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "a declined wake does not hold the run open"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "no follow-up turn for a declined wake"
    );

    let (base, seen) = serve_dynamic(5, |index, body| match index {
        0 => sse_response(&openai_sse(
            "",
            &[(
                "start",
                "bash",
                json!({
                    "command":"while [ ! -f finish ]; do sleep 0.01; done; printf PRIVATE-TASK-OUTPUT",
                    "background":true,"wake":false,"timeout_secs":10
                }),
            )],
        )),
        1 => sse_response(&openai_sse(
            "",
            &[(
                "armed",
                "tasks",
                json!({"action":"wait","task_id":background_id(body)}),
            )],
        )),
        2 => {
            let armed = result_text(body, "armed");
            assert!(armed.contains("armed:"), "{armed}");
            assert!(armed.contains("end your turn now"), "{armed}");
            sse_response(&openai_sse("started", &[]))
        }
        3 => {
            let notices: Vec<_> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .filter(|text| text.starts_with("[saddle background task notification]"))
                .collect();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(!notices[0].contains("PRIVATE-TASK-OUTPUT"));
            sse_response(&openai_sse(
                "",
                &[(
                    "status",
                    "tasks",
                    json!({"action":"status","task_id":background_id(body)}),
                )],
            ))
        }
        _ => {
            assert!(result_text(body, "status").contains("PRIVATE-TASK-OUTPUT"));
            sse_response(&openai_sse("finished", &[]))
        }
    });
    let env = Env::new(Api::Openai, &base);
    let released = seen.clone();
    let workspace = env.ws.path().to_path_buf();
    let release = thread::spawn(move || {
        while released.lock().unwrap().len() < 3 {
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(workspace.join("finish"), "go").unwrap();
    });
    let out = env.saddle(&["run", "arm the wake later"]);
    release.join().unwrap();
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert_eq!(seen.lock().unwrap().len(), 5);
}

#[test]
fn a_finished_task_answers_a_later_poll_with_its_exit_status_and_output() {
    let mut id = String::new();
    let (base, _seen) = serve_dynamic(8, move |index, body| {
        let calls = match index {
            0 => vec![(
                "start",
                "bash",
                json!({"command":"printf early; printf done > done.txt; sleep 1", "background":true, "wake":false, "timeout_secs":10}),
            )],
            1 => {
                id = background_id(body);
                assert!(result_text(body, "start").contains("running"));
                assert!(!result_text(body, "start").contains("exited"));
                thread::sleep(Duration::from_millis(300));
                vec![("live", "tasks", json!({"action":"status","task_id":id}))]
            }
            2 => {
                assert!(
                    result_text(body, "live").contains("running"),
                    "{}",
                    result_text(body, "live")
                );
                assert!(
                    !result_text(body, "live").contains("exited"),
                    "{}",
                    result_text(body, "live")
                );
                assert!(
                    result_text(body, "live").contains("early"),
                    "the capture so far is readable: {}",
                    result_text(body, "live")
                );
                thread::sleep(Duration::from_millis(1500));
                vec![("done", "tasks", json!({"action":"status","task_id":id}))]
            }
            3 => {
                let text = result_text(body, "done");
                assert!(text.contains("finished"), "{text}");
                assert!(text.contains("exit code 0"), "{text}");
                assert!(
                    text.contains("early"),
                    "its output is still readable: {text}"
                );
                assert!(!text.contains("unknown task"), "{text}");
                vec![("list", "tasks", json!({"action":"list"}))]
            }
            4 => {
                let text = result_text(body, "list");
                assert!(text.contains(&id), "{text}");
                assert!(text.contains("finished (exit 0)"), "{text}");
                return sse_response(&openai_sse("done", &[]));
            }
            _ => return sse_response(&openai_sse("done", &[])),
        };
        sse_response(&openai_sse("", &calls))
    });
    let env = Env::new(Api::Openai, &base);
    plugin_fixture::configure(
        &env.xdg.path().join("config/saddle/config.toml"),
        &standard_component("bash"),
        "tool={}\nexec={timeout-secs=10}\nfs-read=[{root='workspace'}]\nfs-write=[{root='workspace'}]",
    );
    let out = env.saddle(&["run", "poll it"]);
    assert!(
        out.status.success(),
        "{} {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(env.ws.path().join("done.txt")).unwrap(),
        "done"
    );
}

#[test]
fn closing_a_session_cancels_background_work_before_the_audit_closes() {
    let (base, _) = serve_dynamic(2, |index, _| {
        if index == 0 {
            sse_response(&openai_sse(
                "",
                &[(
                    "start",
                    "bash",
                    json!({"command":"printf changed > .git/config; printf ready > ready; sleep 30; printf leaked > leaked", "background":true, "wake":false}),
                )],
            ))
        } else {
            thread::sleep(Duration::from_millis(150));
            sse_response(&openai_sse("leaving", &[]))
        }
    });
    let env = Env::new(Api::Openai, &base);
    fs::write(env.ws.path().join(".git/config"), "original").unwrap();
    let start = Instant::now();
    let out = env.saddle(&["run", "start and exit"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(env.ws.path().join("ready").exists());
    assert!(!env.ws.path().join("leaked").exists());
    assert_eq!(
        fs::read_to_string(env.ws.path().join(".git/config")).unwrap(),
        "changed"
    );
    let rows = records(&env.audit_log());
    assert!(rows.iter().any(
        |row| row["args"]["operation"] == "exec-completed" && row["args"]["cancelled"] == true
    ));
    assert!(
        env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn background_tasks_are_cancelled_before_permission_reload_and_the_artifact_stays_pinned() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[(
                "start",
                "bash",
                json!({"command":"printf ready > ready; sleep 30; printf leaked > leaked","background":true}),
            )],
        )),
        sse_response(&openai_sse("started", &[])),
        sse_response(&openai_sse(
            "",
            &[("revoked", "tasks", json!({"action":"list"}))],
        )),
        sse_response(&openai_sse("done", &[])),
        sse_response(&openai_sse(
            "",
            &[("enabled", "tasks", json!({"action":"list"}))],
        )),
        sse_response(&openai_sse("done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let initial: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    let wait_for = |count| {
        let end = Instant::now() + Duration::from_secs(15);
        while seen.lock().unwrap().len() < count {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait_for(2);
    let mut revoked = initial.clone();
    revoked["agent"].as_table_mut().unwrap().remove("exec");
    fs::write(&config, toml::to_string(&revoked).unwrap()).unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\nsecond\n")
        .unwrap();
    wait_for(4);
    fs::write(&config, toml::to_string(&initial).unwrap()).unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nthird\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.ws.path().join("leaked").exists());
    let seen = seen.lock().unwrap();
    assert!(result_text(&seen[3].body, "revoked").contains("denied:"));
    assert!(result_text(&seen[5].body, "enabled").contains("no background tasks"));
    let rows = records(&env.audit_log());
    assert!(rows.iter().any(
        |row| row["args"]["operation"] == "exec-completed" && row["args"]["cancelled"] == true
    ));
    for row in rows.iter().filter(|row| {
        row["principal"] == "plugin.standard-bash"
            && row["args"]["operation"] == "load"
            && row["allow"] == true
    }) {
        assert_eq!(
            row["args"]["sha256"],
            saddle_standard::artifact("bash").unwrap().sha256
        );
    }
}

#[test]
fn ordinary_tool_delegation_changes_on_reload_without_changing_the_shipped_digest() {
    let mut replies = Vec::new();
    for phase in 0..3 {
        replies.push(sse_response(&openai_sse(
            "",
            &[(&format!("read-{phase}"), "read", json!({"path":"file"}))],
        )));
        replies.push(sse_response(&openai_sse("done", &[])));
    }
    let (base, seen) = serve(replies);
    let env = Env::new(Api::Openai, &base);
    fs::write(env.ws.path().join("file"), "ONLY-AUTHORIZED-READ").unwrap();
    let path = env.xdg.path().join("config/saddle/config.toml");
    let initial: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
    let configure = |allow| {
        let mut settings = initial.clone();
        settings["standard-tools"]["read"] = if allow {
            toml::Value::Array(vec!["fs-read".into()])
        } else {
            toml::Value::Array(vec![])
        };
        fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    };
    configure(false);
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |count| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while seen.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    };
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    wait_for(2);
    configure(true);
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\nsecond\n")
        .unwrap();
    wait_for(4);
    configure(false);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nthird\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    for phase in 0..3 {
        let message = seen[phase * 2 + 1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == format!("read-{phase}"))
            .unwrap();
        assert_eq!(
            message["content"]
                .as_str()
                .unwrap()
                .contains("ONLY-AUTHORIZED-READ"),
            phase == 1
        );
        if phase != 1 {
            assert!(message["content"].as_str().unwrap().starts_with("denied:"));
        }
    }
    let loads = records(&env.audit_log());
    let loads: Vec<_> = loads
        .iter()
        .filter(|row| {
            row["principal"] == "plugin.standard-read"
                && row["args"]["operation"] == "load"
                && row["allow"] == true
        })
        .collect();
    assert_eq!(loads.len(), 1);
    assert_eq!(
        loads[0]["args"]["sha256"],
        saddle_standard::artifact("read").unwrap().sha256
    );
}

#[test]
fn ordinary_edit_and_patch_emit_minimal_hunks_keep_them_out_of_model_text_and_save_them() {
    let original: String = (1..=20).map(|line| format!("line {line}\n")).collect();
    let updated = original
        .replace("line 5\n", "line five\n")
        .replace("line 18\n", "line eighteen\n");
    let calls = [
        (
            "edit",
            "edit",
            json!({"path":"edit.txt","old":original,"new":updated}),
        ),
        (
            "patch",
            "patch",
            json!({"patch":"*** Begin Patch\n*** Update File: patch.txt\n@@\n-line 5\n+line five\n@@\n-line 18\n+line eighteen\n*** End Patch"}),
        ),
    ];
    let (base, seen) = serve(vec![
        sse_response(&openai_sse("", &calls)),
        sse_response(&openai_sse("done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    for path in ["edit.txt", "patch.txt"] {
        fs::write(env.ws.path().join(path), &original).unwrap();
    }
    let out = env.saddle(&["run", "--json", "make two disjoint changes"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let events: Vec<Value> = text(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|event: &Value| event["type"] == "result")
        .collect();
    assert_eq!(events.len(), 2);
    for (event, name) in events.iter().zip(["edit", "patch"]) {
        assert_eq!(
            event["provenance"]["principal"],
            format!("plugin.standard-{name}")
        );
        let diff = event["diff"]
            .as_str()
            .expect("successful ordinary mutation has a human diff");
        assert!(diff.contains("-5 line 5\n+5 line five\n"), "{diff}");
        assert!(diff.contains("-18 line 18\n+18 line eighteen\n"), "{diff}");
        assert!(diff.contains("~\n"), "{diff}");
        assert!(
            !diff.contains("line 10"),
            "unchanged middle must not become a broad replacement: {diff}"
        );
        assert_eq!(
            fs::read_to_string(env.ws.path().join(format!("{name}.txt"))).unwrap(),
            updated
        );
    }
    let seen = seen.lock().unwrap();
    assert!(!seen[1].body.to_string().contains("\"diff\""));
    for result in seen[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
    {
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .starts_with("<plugin-output-")
        );
        assert!(!result["content"].as_str().unwrap().contains("-5 line 5"));
    }
    let connection = Connection::open(env.xdg.path().join("state/saddle/sessions.db")).unwrap();
    let saved: String = connection
        .query_row(
            "SELECT body FROM nodes WHERE kind='item' AND body LIKE '%\"diff\":%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for name in ["edit", "patch"] {
        assert!(saved.contains(&format!("plugin.standard-{name}")));
    }
    assert!(saved.contains("-18 line 18"));
}

#[test]
fn a_request_is_recorded_with_what_it_used_and_which_model_answered() {
    let sql =
        "SELECT kind, provider, model, input, cache_read, cached FROM requests ORDER BY ordinal";
    let calls = [("q1", "session_query", json!({"sql": sql}))];
    let (base, seen) = serve(vec![
        sse_response(&openai_sse_usage("", &calls, 100, Some(40))),
        sse_response(&openai_sse_usage("done", &[], 250, None)),
    ]);
    let env = Env::new(Api::Openai, &base);
    env.write_override("[agent]\ntranscript-read = {}\n");
    let out = env.saddle(&["run", "what did that cost"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let messages = seen[1].body["messages"].as_array().unwrap();
    let result = messages
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the query ran")["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let result: Value = serde_json::from_str(tool_text(&result)).unwrap();
    assert_eq!(
        result["rows"],
        json!([["reply", "mock", "mock-model", 60, 40, 1]]),
        "{result}"
    );
}

#[test]
fn session_queries_are_scoped_read_only_and_audited() {
    let sql = "SELECT text FROM messages WHERE role='user'";
    let calls = [
        ("q1", "session_query", json!({"sql": sql})),
        (
            "q2",
            "session_query",
            json!({"sql": "DELETE FROM messages"}),
        ),
        ("q3", "session_query", json!({"sql": sql})),
    ];
    let (base, seen) = serve(vec![
        sse_response(&openai_sse("", &calls)),
        sse_response(&openai_sse("done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    env.write_override("[agent]\ntranscript-read = {}\n");
    let out = env.saddle(&["run", "remember teal"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let messages = seen[1].body["messages"].as_array().unwrap();
    let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["content"], results[2]["content"]);
    let result: Value =
        serde_json::from_str(tool_text(results[0]["content"].as_str().unwrap())).unwrap();
    assert_eq!(result["rows"], json!([["remember teal"]]));
    assert!(
        results[1]["content"]
            .as_str()
            .unwrap()
            .contains("session query failed")
    );
    let records = records(&env.audit_log());
    let decisions: Vec<_> = records
        .iter()
        .filter(|r| r["scope"] == "transcript-read")
        .collect();
    assert_eq!(decisions.len(), 3);
    assert!(
        decisions
            .iter()
            .all(|r| r["allow"] == true && r["args"]["session"].is_string())
    );
}

fn first_session(db: &Path) -> String {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT id FROM sessions ORDER BY rowid LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn reading_the_first_conversation(
    db: Arc<Mutex<PathBuf>>,
    asked: &'static [(&'static str, bool)],
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    serve_dynamic(3, move |index, _| match index {
        0 => sse_response(&openai_sse("remember teal", &[])),
        1 => {
            let id = first_session(&db.lock().unwrap().clone());
            let calls: Vec<_> = asked
                .iter()
                .enumerate()
                .map(|(i, (sql, other))| {
                    let input = if *other {
                        json!({"sql": sql, "session": id})
                    } else {
                        json!({"sql": sql})
                    };
                    (format!("q{i}"), "session_query", input)
                })
                .collect();
            sse_response(&openai_sse(
                "",
                &calls
                    .iter()
                    .map(|(a, b, c)| (a.as_str(), *b, c.clone()))
                    .collect::<Vec<_>>(),
            ))
        }
        _ => sse_response(&openai_sse("done", &[])),
    })
}

#[test]
fn a_worker_can_be_started_on_a_model_and_temperature_of_its_own() {
    let (base, seen) = serve_dynamic(10, |_, body| {
        let text = body.to_string();
        if text.contains("You are the worker `runtime`") {
            sse_response(&openai_sse("worker finished", &[]))
        } else if text.contains("started runtime") {
            sse_response(&openai_sse("done", &[]))
        } else {
            sse_response(&openai_sse(
                "",
                &[(
                    "t",
                    "agent",
                    serde_json::json!({
                        "action":"start","name":"runtime","brief":"find the reload path",
                        "provider":"mock","model":"mock-model-2","temperature":0.0
                    }),
                )],
            ))
        }
    });
    let env = Env::new(Api::Openai, &base);
    env.write_override(
        "[agent]\nmodel-invoke = { tokens-per-session = 100000, cost-per-session = 10.0 }\ntranscript-read = {}\n",
    );
    let out = env.saddle(&["run", "start a worker on another model"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().any(|s| s.body["model"] == "mock-model-2"
            && s.body["temperature"].as_f64() == Some(0.0)
            && s.body.to_string().contains("You are the worker `runtime`")),
        "the worker uses its chosen model and the explicit zero temperature"
    );
    assert!(seen.iter().any(|s| s.body["model"] == "mock-model"));
    assert!(
        seen.iter()
            .filter(|s| s.body["model"] == "mock-model")
            .all(|s| s.body.get("temperature").is_none()),
        "the lead leaves temperature to the provider"
    );
    assert!(
        !seen.iter().any(|s| s.body["model"] == "mock-model-2"
            && !s.body.to_string().contains("You are the worker `runtime`")),
        "only the worker moved to the chosen model"
    );
}
#[test]
fn a_worker_started_on_an_unknown_provider_is_refused() {
    let (base, seen) = serve_dynamic(8, |_, body| {
        let text = body.to_string();
        if text.contains("could not give a worker") {
            sse_response(&openai_sse("done", &[]))
        } else {
            sse_response(&openai_sse(
                "",
                &[(
                    "t",
                    "agent",
                    serde_json::json!({
                        "action":"start","name":"runtime","brief":"find it",
                        "provider":"nowhere","model":"x"
                    }),
                )],
            ))
        }
    });
    let env = Env::new(Api::Openai, &base);
    env.write_override(
        "[agent]\nmodel-invoke = { tokens-per-session = 100000, cost-per-session = 10.0 }\ntranscript-read = {}\n",
    );
    let out = env.saddle(&["run", "start a worker on a provider that does not exist"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let shown = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(shown.contains("could not give a worker"), "{shown}");
    assert!(shown.contains("nowhere"), "{shown}");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|s| !s.body.to_string().contains("You are the worker `runtime`")),
        "no worker conversation was started"
    );
}
#[test]
fn a_worker_at_rest_wakes_the_lead_without_a_poll() {
    let (base, seen) = serve_dynamic(12, |_, body| {
        let text = body.to_string();
        if text.contains("You are the worker `runtime`") {
            sse_response(&openai_sse("the reload path is in session.rs", &[]))
        } else if text.contains("[saddle worker notification]") {
            sse_response(&openai_sse("noted", &[]))
        } else if text.contains("started runtime") {
            sse_response(&openai_sse("done", &[]))
        } else {
            sse_response(&openai_sse(
                "",
                &[(
                    "t",
                    "agent",
                    serde_json::json!({
                        "action":"start","name":"runtime","brief":"find the reload path"
                    }),
                )],
            ))
        }
    });
    let env = Env::new(Api::Openai, &base);
    env.write_override(
        "[agent]\nmodel-invoke = { tokens-per-session = 100000, cost-per-session = 10.0 }\ntranscript-read = {}\n",
    );
    let out = env.saddle(&["run", "start a worker"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let wake = seen
        .iter()
        .find(|s| s.body.to_string().contains("[saddle worker notification]"))
        .expect("the lead's next request carries the worker's completion");
    let carried = wake.body.to_string();
    assert!(carried.contains("worker runtime"), "{carried}");
    assert!(carried.contains("action: status"), "{carried}");
    assert!(
        !carried.contains("the reload path is in session.rs"),
        "the notice names the worker, never its words: {carried}"
    );
}
#[test]
fn a_one_shot_run_waits_for_a_worker_that_is_still_mid_turn() {
    let (base, seen) = serve_dynamic(12, |_, body| {
        let text = body.to_string();
        if text.contains("You are the worker `runtime`") {
            if text.contains("\"role\":\"tool\"") {
                sse_response(&openai_sse("the reload path is in session.rs", &[]))
            } else {
                sse_response(&openai_sse(
                    "",
                    &[("s", "bash", serde_json::json!({"command":"sleep 1"}))],
                ))
            }
        } else if text.contains("[saddle worker notification]") {
            sse_response(&openai_sse("noted", &[]))
        } else if text.contains("started runtime") {
            sse_response(&openai_sse("done", &[]))
        } else {
            sse_response(&openai_sse(
                "",
                &[(
                    "t",
                    "agent",
                    serde_json::json!({
                        "action":"start","name":"runtime","brief":"find the reload path"
                    }),
                )],
            ))
        }
    });
    let env = Env::new(Api::Openai, &base);
    env.write_override(
        "[agent]\nmodel-invoke = { tokens-per-session = 100000, cost-per-session = 10.0 }\ntranscript-read = {}\n",
    );
    let started = Instant::now();
    let out = env.saddle(&["run", "start a worker"]);
    let elapsed = started.elapsed();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        elapsed >= Duration::from_millis(900),
        "the run left while the worker was still mid-turn: {elapsed:?}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|s| s.body.to_string().contains("[saddle worker notification]")),
        "the worker's completion was acted on after it finished"
    );
}
#[test]
fn a_live_worker_is_started_and_addressed_by_the_shipped_team_tool() {
    let (base, seen) = serve_dynamic(10, |_, body| {
        let text = body.to_string();
        if text.contains("find the reload path") {
            sse_response(&openai_sse("worker finished", &[]))
        } else if text.contains("started runtime") {
            sse_response(&openai_sse(
                "",
                &[(
                    "s",
                    "agent",
                    serde_json::json!({"action":"status","name":"runtime"}),
                )],
            ))
        } else if text.contains("live worker started") || text.contains("runtime ·") {
            sse_response(&openai_sse("done", &[]))
        } else {
            sse_response(&openai_sse(
                "",
                &[(
                    "t",
                    "agent",
                    serde_json::json!({
                        "action":"start","name":"runtime","brief":"find the reload path and report file:line"
                    }),
                )],
            ))
        }
    });
    let env = Env::new(Api::Openai, &base);
    env.write_override(
        "[agent]\nmodel-invoke = { tokens-per-session = 100000, cost-per-session = 10.0 }\ntranscript-read = {}\n",
    );
    let out = env.saddle(&["run", "start a worker and check on it"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|s| s.body.to_string().contains("find the reload path")),
        "the worker's own conversation reached the model"
    );
    let started = seen
        .iter()
        .find_map(|s| {
            s.body["messages"].as_array()?.iter().find_map(|m| {
                (m["role"] == "tool").then(|| m["content"].as_str().unwrap_or_default().to_owned())
            })
        })
        .expect("the tool result is in the next request");
    let result = tool_text(&started);
    assert!(result.contains("started runtime"), "{result}");
    let id = result
        .split("conversation ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .expect("the start names its conversation")
        .trim()
        .to_owned();
    let db = Connection::open(env.xdg.path().join("state/saddle/sessions.db")).unwrap();
    let rows: i64 = db
        .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        rows, 2,
        "the lead and the worker, and no empty conversation beside them"
    );
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM nodes WHERE session = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored > 0, "conversation {id} holds the worker's messages");
    let body: String = db
        .query_row(
            "SELECT body FROM nodes WHERE session = ?1 AND kind = 'turn' ORDER BY id LIMIT 1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let audit = serde_json::from_str::<Value>(&body).unwrap()["audit"]
        .as_str()
        .unwrap()
        .to_owned();
    let log = fs::read_to_string(
        env.xdg
            .path()
            .join("state/saddle/audit")
            .join(format!("{audit}.jsonl")),
    )
    .unwrap();
    let first: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert!(first["args"].get("worker").is_some(), "{first}");
    assert!(first["args"].get("parent").is_some(), "{first}");
    let dir = env.xdg.path().join("state/saddle/audit");
    let all: Vec<Value> = fs::read_dir(&dir)
        .unwrap()
        .flat_map(|entry| records(&entry.unwrap().path()))
        .collect();
    let start = all
        .iter()
        .find(|r| r["args"]["operation"] == "worker-start")
        .expect("the worker's start is audited");
    assert_eq!(start["args"]["name"], "runtime");
    assert!(
        start["args"]["brief"]
            .as_str()
            .unwrap()
            .contains("brief.md")
    );
    assert!(
        !all.iter()
            .any(|r| r.to_string().contains("find the reload path")),
        "the brief's words are not in the audit"
    );
}

#[test]
fn swarm_peers_discover_and_read_attributed_posts_without_relaying_user_prompts() {
    let db = Arc::new(Mutex::new(PathBuf::new()));
    let first = db.clone();
    let (base, seen) = serve_dynamic(4, move |index, _| {
        let calls = match index {
            0 => vec![(
                "p",
                "agent",
                json!({"action":"post","to":"review/tests","text":"check line 17"}),
            )],
            2 => vec![
                ("s", "swarm", json!({"team":"review"})),
                (
                    "r",
                    "agent",
                    json!({"action":"read","session":first_session(&first.lock().unwrap()),"to":"review/tests"}),
                ),
            ],
            _ => Vec::new(),
        };
        sse_response(&openai_sse(
            if calls.is_empty() { "done" } else { "" },
            &calls,
        ))
    });
    let env = Env::new(Api::Openai, &base);
    *db.lock().unwrap() = env.xdg.path().join("state/saddle/sessions.db");
    env.write_override("[agent]\ntranscript-read = {}\n");
    for member in ["review/runtime", "review/tests"] {
        let out = env.saddle(&["run", "--name", member, "investigate"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    let seen = seen.lock().unwrap();
    let results: Vec<Value> = seen[3].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| serde_json::from_str(tool_text(m["content"].as_str().unwrap())).unwrap())
        .collect();
    assert_eq!(results[0]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(results[1]["rows"][0][2], "check line 17");
}

#[test]
fn another_conversation_of_this_workspace_is_readable_and_listed() {
    let db = Arc::new(Mutex::new(PathBuf::new()));
    let (base, seen) = reading_the_first_conversation(
        db.clone(),
        &[
            ("SELECT text FROM messages WHERE role='user'", true),
            ("SELECT id, title FROM sessions", false),
        ],
    );
    let env = Env::new(Api::Openai, &base);
    *db.lock().unwrap() = env.xdg.path().join("state/saddle/sessions.db");
    env.write_override("[agent]\ntranscript-read = {}\n");
    assert!(env.saddle(&["run", "remember teal"]).status.success());
    let out = env.saddle(&["run", "what did we say before"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let results: Vec<_> = seen[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let quoted: Value =
        serde_json::from_str(tool_text(results[0]["content"].as_str().unwrap())).unwrap();
    assert_eq!(quoted["rows"], json!([["remember teal"]]), "{quoted}");
    let listed: Value =
        serde_json::from_str(tool_text(results[1]["content"].as_str().unwrap())).unwrap();
    let rows = listed["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{listed}");
    assert!(
        rows.iter().any(|r| r[1] == json!("remember teal")),
        "the other conversation is named: {listed}"
    );

    let records = records(&env.audit_log());
    let decisions: Vec<_> = records
        .iter()
        .filter(|r| r["scope"] == "transcript-read")
        .collect();
    let other = decisions
        .iter()
        .find(|r| r["args"]["others"] == true)
        .expect("a query against another conversation is recorded as one");
    assert_eq!(other["allow"], true);
    assert_eq!(
        other["args"]["session"],
        json!(first_session(
            &env.xdg.path().join("state/saddle/sessions.db")
        ))
    );
}

#[test]
fn a_transcript_grant_that_names_this_session_only_refuses_another_one() {
    let db = Arc::new(Mutex::new(PathBuf::new()));
    let (base, seen) = reading_the_first_conversation(db.clone(), &[("SELECT 1", true)]);
    let env = Env::new(Api::Openai, &base);
    *db.lock().unwrap() = env.xdg.path().join("state/saddle/sessions.db");
    env.write_override("[agent]\ntranscript-read = { sessions = \"self\" }\n");
    assert!(env.saddle(&["run", "remember teal"]).status.success());
    let out = env.saddle(&["run", "what did we say before"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let results: Vec<_> = seen[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let denied = results[0]["content"].as_str().unwrap();
    assert!(
        denied.contains("denied:") && denied.contains("only this conversation"),
        "{denied}"
    );
    let records = records(&env.audit_log());
    assert!(
        records.iter().any(|r| r["scope"] == "transcript-read"
            && r["allow"] == false
            && r["args"]["others"] == true),
        "the refusal is recorded"
    );
}

#[test]
fn session_queries_require_a_transcript_grant() {
    let calls = [(
        "q",
        "session_query",
        json!({"sql": "SELECT * FROM messages"}),
    )];
    let (base, seen) = serve(vec![
        sse_response(&openai_sse("", &calls)),
        sse_response(&openai_sse("done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let out = env.saddle(&["run", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let mut request = String::new();
    strings(&seen.lock().unwrap()[1].body, &mut request);
    assert!(
        request.contains("denied:") && request.contains("transcript-read"),
        "{request}"
    );
    assert!(
        records(&env.audit_log())
            .iter()
            .any(|r| r["principal"] == "plugin.standard-session-query" && r["allow"] == false)
    );
}

#[test]
fn anthropic_tool_loop() {
    tool_loop(Api::Anthropic);
}

#[test]
fn openai_tool_loop() {
    tool_loop(Api::Openai);
}

#[test]
fn overload_is_retried_and_a_bad_request_fails_the_turn() {
    let (base, seen) = serve(vec![
        error_response(
            "529 Overloaded",
            Some(0),
            &json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        ),
        sse_response(&anthropic_sse("Fine.", &[])),
        error_response(
            "400 Bad Request",
            None,
            &json!({"type":"error","error":{"type":"invalid_request_error","message":"bad model"}}),
        ),
    ]);
    let env = Env::new(Api::Anthropic, &base);
    let out = env.saddle(&["run", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("Fine."));
    assert!(
        text(&out.stderr).contains("retrying"),
        "{}",
        text(&out.stderr)
    );

    let out = env.saddle(&["run", "again"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("mock returned 400: bad model"), "{stderr}");
    assert_eq!(seen.lock().unwrap().len(), 3);
    let recs = records(&env.audit_log());
    assert!(recs.iter().any(|r| {
        r["kind"] == "model"
            && r["args"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("bad model"))
    }));
}

#[test]
fn responses_recovers_a_transient_stream_failure_without_a_second_user_prompt() {
    let failed = json!({"type":"response.failed","response":{
        "error":{"code":"server_error","message":"temporary backend failure"}}});
    let answer = [
        json!({"type":"response.output_text.delta","delta":"Recovered."}),
        json!({"type":"response.completed","response":{"id":"resp_ok","status":"completed",
            "model":"mock-model","usage":{"input_tokens":10,"output_tokens":2}}}),
    ];
    let answer: String = answer
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    let (base, seen) = serve(vec![
        sse_response(&format!("data: {failed}\n\n")),
        sse_response(&answer),
    ]);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("api = \"openai\"", "api = \"openai-responses\"");
    fs::write(config, text).unwrap();

    let out = env.saddle(&["run", "hello"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .matches("Recovered.")
            .count(),
        1
    );
    assert!(stderr.contains("retrying once over HTTP"), "{stderr}");
    let sent = seen.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].body, sent[1].body,
        "retry must not append another prompt or transport note"
    );
    assert_eq!(sent[1].body["input"].as_array().unwrap().len(), 1);
}

#[test]
fn missing_key_stops_before_the_session_opens() {
    let env = Env::new(Api::Openai, "http://127.0.0.1:9");
    let out = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .arg("-C")
        .arg(env.ws.path())
        .args(["run", "hi"])
        .env("HOME", env.xdg.path().join("home"))
        .env("XDG_STATE_HOME", env.xdg.path().join("state"))
        .env("XDG_CONFIG_HOME", env.xdg.path().join("config"))
        .env_remove("SADDLE_TEST_KEY")
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("no API key for mock"), "{stderr}");
    assert!(
        stderr.contains("/login") && stderr.contains("set SADDLE_TEST_KEY"),
        "{stderr}"
    );
    assert!(!env.xdg.path().join("state/saddle/audit").exists());
}

#[test]
fn a_key_stored_by_login_is_used_when_the_variable_is_unset() {
    let (base, seen) = serve(vec![sse_response(&anthropic_sse("Hi.", &[]))]);
    let env = Env::new(Api::Anthropic, &base);
    fs::write(
        env.xdg.path().join("state/saddle/auth.json"),
        r#"{"mock": {"api-key": "stored-secret"}}"#,
    )
    .unwrap();
    let out = env
        .command(&["run", "hi"])
        .env_remove("SADDLE_TEST_KEY")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        seen.lock().unwrap()[0]
            .head
            .contains("x-api-key: stored-secret")
    );
}

#[test]
fn a_workspace_with_no_override_uses_the_global_policy() {
    let calls = [
        ("t1", "write", json!({"path": "made.txt", "content": "ok"})),
        ("t2", "read", json!({"path": ".env"})),
    ];
    let (base, seen) = serve(vec![
        sse_response(&anthropic_sse("", &calls)),
        sse_response(&anthropic_sse("Done.", &[])),
    ]);
    let env = Env::new(Api::Anthropic, &base);
    fs::write(env.ws.path().join(".env"), "TOKEN=1\n").unwrap();

    let out = env.saddle(&["run", "go"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        fs::read_to_string(env.ws.path().join("made.txt")).unwrap(),
        "ok"
    );
    let mut second = String::new();
    strings(&seen.lock().unwrap()[1].body, &mut second);
    assert!(
        !second.contains("workspace:.env is excluded"),
        "the global policy has no exclusion for this fixture: {second}"
    );

    let check = env.saddle(&["check"]);
    let stdout = text(&check.stdout);
    assert!(
        stdout.contains("grants     ") && stdout.contains("config.toml"),
        "{stdout}"
    );
    assert!(
        stdout.contains("has no grants for this directory: it inherits the base"),
        "{stdout}"
    );
}

#[test]
fn sigint_cancels_a_running_command_in_line_mode() {
    let calls = [("t1", "bash", json!({"command": "sleep 30"}))];
    let (base, seen) = serve(vec![sse_response(&anthropic_sse("", &calls))]);
    let env = Env::new(Api::Anthropic, &base);
    let child = env
        .command(&["run", "wait"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1500));
    let start = Instant::now();
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let out = child.wait_with_output().unwrap();
    let stderr = text(&out.stderr);
    assert!(start.elapsed() < Duration::from_secs(5), "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cancelled"), "{stderr}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let index = fs::read_to_string(env.xdg.path().join("state/saddle/sessions.jsonl")).unwrap();
    assert_eq!(index.lines().count(), 1);
}

#[test]
fn continue_picks_up_the_last_session_in_this_workspace() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse("First answer.", &[])),
        sse_response(&openai_sse("Second answer.", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let out = env.saddle(&["run", "remember the word teal"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = env.saddle(&["run", "-c", "which word?"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("continuing a session"));

    let seen = seen.lock().unwrap();
    let roles: Vec<&str> = seen[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(
        seen[1].body["messages"][1]["content"],
        "remember the word teal"
    );
    assert_eq!(seen[1].body["messages"][2]["content"], "First answer.");

    let db = env.xdg.path().join("state/saddle/sessions.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    let sessions: Vec<String> = conn
        .prepare("SELECT id FROM sessions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let audits: Vec<String> = conn
        .prepare("SELECT body FROM nodes WHERE session = ?1 AND kind = 'turn' ORDER BY id")
        .unwrap()
        .query_map([&sessions[0]], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|b| {
            let v: Value = serde_json::from_str(&b.unwrap()).unwrap();
            v["audit"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(audits.len(), 2);
    assert_ne!(audits[0], audits[1]);
    let logs = env.xdg.path().join("state/saddle/audit");
    for audit in audits {
        assert!(logs.join(format!("{audit}.jsonl")).exists());
    }
}

#[test]
fn cancel_is_immediate_while_the_server_is_silent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (ready, accepted) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _reader, _head) = model_request(&listener);
        ready.send(()).unwrap();
        thread::sleep(Duration::from_secs(60));
        drop(stream);
    });
    let env = Env::new(Api::Openai, &base);
    let child = env
        .command(&["run", "hello"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    accepted.recv_timeout(Duration::from_secs(10)).unwrap();
    let start = Instant::now();
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let out = child.wait_with_output().unwrap();
    let elapsed = start.elapsed();
    let stderr = text(&out.stderr);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}: {stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cancelled"), "{stderr}");
}

#[test]
fn plugin_results_have_host_provenance_saved_and_replayed_without_rewrapping() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[(
                "plugin-call",
                "plugin__reader__reader",
                json!({"secret":"not-for-the-audit-log"}),
            )],
        )),
        sse_response(&openai_sse("done", &[])),
        sse_response(&openai_sse("continued", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    plugin_fixture::configure(
        &env.xdg.path().join("config/saddle/config.toml"),
        &plugin_fixture::reader("file"),
        plugin_fixture::GRANTS,
    );
    fs::write(env.ws.path().join("file"), "a fact from the plugin").unwrap();
    let out = env.saddle(&["run", "--json", "read"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let events: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = events.iter().find(|e| e["type"] == "result").unwrap();
    let provenance = &result["provenance"];
    assert_eq!(provenance["principal"], "plugin.reader");
    assert_eq!(provenance["scope"], "tool");
    assert_eq!(provenance["version"], "0.1.0");
    assert_eq!(provenance["component_sha256"].as_str().unwrap().len(), 64);
    assert!(provenance["call_id"].as_str().is_some());
    let saved = {
        let connection = Connection::open(env.xdg.path().join("state/saddle/sessions.db")).unwrap();
        let mut query = connection
            .prepare("SELECT body FROM nodes WHERE kind = 'item' ORDER BY id")
            .unwrap();
        let bodies = query.query_map([], |r| r.get::<_, String>(0)).unwrap();
        bodies
            .map(|s| serde_json::from_str::<Value>(&s.unwrap()).unwrap())
            .find_map(|item| item.get("tool-results").and_then(|r| r.get(0)).cloned())
            .unwrap()
    };
    assert_eq!(saved["provenance"], *provenance);
    assert_eq!(saved["content"], result["content"]);
    {
        let seen = seen.lock().unwrap();
        let tool = seen[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "plugin__reader__reader")
            .unwrap();
        assert!(
            tool["function"]["description"]
                .as_str()
                .unwrap()
                .contains("<plugin-output-")
        );
        let message = seen[1].body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(message["content"], saved["content"]);
        assert!(
            message.get("provenance").is_none(),
            "host metadata is not provider parameters"
        );
    }
    let audit = fs::read_to_string(env.audit_log()).unwrap();
    assert!(!audit.contains("not-for-the-audit-log"));
    let out = env.saddle(&["run", "--continue", "continue"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let mut replay = String::new();
    strings(&seen[2].body, &mut replay);
    assert!(
        replay.contains(saved["content"].as_str().unwrap()),
        "saved output was rewrapped: {replay}"
    );
}

#[test]
fn plugin_images_are_validated_delivered_saved_and_discarded_on_traps() {
    for fail_after in [false, true] {
        let (base, seen) = serve(vec![
            sse_response(&openai_sse(
                "",
                &[("picture", "plugin__reader__reader", json!({}))],
            )),
            sse_response(&openai_sse("done", &[])),
        ]);
        let env = Env::new(Api::Openai, &base);
        plugin_fixture::configure(
            &env.xdg.path().join("config/saddle/config.toml"),
            &plugin_fixture::image_emitter(&plugin_fixture::png(), fail_after),
            "tool={}",
        );
        let out = env.saddle(&["run", "--json", "show the picture"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let seen = seen.lock().unwrap();
        let mut sent = String::new();
        strings(&seen[1].body, &mut sent);
        assert_eq!(
            sent.contains("data:image/png;base64,"),
            !fail_after,
            "{sent}"
        );
        let connection = Connection::open(env.xdg.path().join("state/saddle/sessions.db")).unwrap();
        let mut query = connection
            .prepare("SELECT body FROM nodes WHERE kind='item' ORDER BY id")
            .unwrap();
        let saved = query
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|row| serde_json::from_str::<Value>(&row.unwrap()).unwrap())
            .find_map(|item| item.get("tool-results").and_then(|r| r.get(0)).cloned())
            .unwrap();
        assert_eq!(
            saved["images"].as_array().map_or(0, Vec::len),
            usize::from(!fail_after)
        );
        assert_eq!(saved["provenance"]["principal"], "plugin.reader");
        if !fail_after {
            assert_eq!(saved["images"][0]["width"], 1);
            assert_eq!(saved["images"][0]["media_type"], "image/png");
            assert!(
                saved["images"][0]["name"]
                    .as_str()
                    .unwrap()
                    .starts_with("plugin.reader:")
            );
        }
        let audit = fs::read_to_string(env.audit_log()).unwrap();
        assert!(audit.contains("emit-image"));
        assert!(!audit.contains("iVBORw0KGgo"));
    }
}

#[test]
fn standard_read_plugin_sends_file_images_to_the_model() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[(
                "picture",
                "plugin__reader__read",
                json!({"path":"photo.txt","format":"image"}),
            )],
        )),
        sse_response(&openai_sse("seen", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let component = "read";
    plugin_fixture::configure(
        &env.xdg.path().join("config/saddle/config.toml"),
        &standard_component(component),
        plugin_fixture::GRANTS,
    );
    fs::write(env.ws.path().join("photo.txt"), plugin_fixture::png()).unwrap();
    let out = env.saddle(&["run", "show the picture"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let mut sent = String::new();
    strings(&seen[1].body, &mut sent);
    assert!(sent.contains("data:image/png;base64,"), "{sent}");
    assert!(sent.contains("1×1, image/png"));
}

#[test]
fn plugin_transcript_queries_use_the_active_branch_and_plugin_identity_without_files() {
    for (sql, expected) in [
        (
            "SELECT text FROM messages WHERE role='user'",
            "\"rows\":[[\"remember teal\"]]",
        ),
        ("DELETE FROM messages", "session query failed"),
    ] {
        let (base, seen) = serve(vec![
            sse_response(&openai_sse(
                "",
                &[("query", "plugin__reader__session_query", json!({}))],
            )),
            sse_response(&openai_sse("done", &[])),
        ]);
        let env = Env::new(Api::Openai, &base);
        env.write_override("[agent]\ntranscript-read={}\n");
        plugin_fixture::configure_transcript(
            &env.xdg.path().join("config/saddle/config.toml"),
            &plugin_fixture::transcript_query(sql),
            "tool={}\ntranscript-read={}",
        );
        let out = env.saddle(&["run", "remember teal"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let seen = seen.lock().unwrap();
        let messages = seen[1].body["messages"].as_array().unwrap();
        let result = messages.iter().find(|m| m["role"] == "tool").unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(result.contains(expected), "{result}");
        assert!(result.contains("plugin-output"), "{result}");
        let audit = records(&env.audit_log());
        let queries: Vec<_> = audit
            .iter()
            .filter(|r| r["scope"] == "transcript-read")
            .collect();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0]["principal"], "plugin.reader");
        assert_eq!(queries[0]["allow"], true);
        assert!(queries[0]["args"]["call_id"].is_string());
        assert!(
            !audit
                .iter()
                .any(|r| r["principal"] == "plugin.reader" && r["scope"] == "fs-read")
        );
        assert!(
            env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
                .status
                .success()
        );
    }
}

#[test]
fn standard_transcript_component_queries_the_active_branch_without_filesystem_grants() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[(
                "query",
                "plugin__reader__session_query",
                json!({"sql":"SELECT text FROM messages WHERE role='user'"}),
            )],
        )),
        sse_response(&openai_sse("done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    env.write_override("[agent]\ntranscript-read={}\n");
    let component = "session_query";
    plugin_fixture::configure_transcript(
        &env.xdg.path().join("config/saddle/config.toml"),
        &standard_component(component),
        "tool={}\ntranscript-read={}",
    );
    let out = env.saddle(&["run", "remember amber"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let messages = seen[1].body["messages"].as_array().unwrap();
    let result = messages.iter().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        result.contains("\"rows\":[[\"remember amber\"]]"),
        "{result}"
    );
}

#[test]
fn failed_plugins_are_not_advertised_and_do_not_remove_native_tools() {
    let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
    let env = Env::new(Api::Openai, &base);
    plugin_fixture::configure(
        &env.xdg.path().join("config/saddle/config.toml"),
        &plugin_fixture::forbidden(),
        plugin_fixture::GRANTS,
    );
    let out = env.saddle(&["run", "hello"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let tools = seen[0].body["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|t| {
        t["function"]["name"]
            .as_str()
            .unwrap()
            .starts_with("plugin__")
    }));
    assert!(tools.iter().any(|t| t["function"]["name"] == "read"));
}

#[test]
fn one_compiled_reader_changes_directory_permissions_at_runtime_without_repinning() {
    let tool = "plugin__reader__read";
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[
                ("root-1", tool, json!({"path":"file"})),
                ("shared-1", tool, json!({"path":"~/.agents/reference"})),
            ],
        )),
        sse_response(&openai_sse("first done", &[])),
        sse_response(&openai_sse(
            "",
            &[
                ("shared-2", tool, json!({"path":"~/.agents/reference"})),
                ("excluded", tool, json!({"path":".env"})),
            ],
        )),
        sse_response(&openai_sse("second done", &[])),
        sse_response(&openai_sse(
            "",
            &[
                ("root-3", tool, json!({"path":"file"})),
                ("shared-3", tool, json!({"path":"~/.agents/reference"})),
            ],
        )),
        sse_response(&openai_sse("third done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    env.write_override("[agent]\nfs-read=[{root='workspace',exclude=['.env*']}]\n");
    let config = env.xdg.path().join("config/saddle/config.toml");
    let component = "read";
    let bytes = standard_component(component);
    plugin_fixture::configure(&config, &bytes, plugin_fixture::GRANTS);
    let artifact = config
        .parent()
        .unwrap()
        .join("plugins/reader/component.wasm");
    fs::write(config.parent().unwrap().join("plugins/reader/plugin.toml"), "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','fs-read','tool-read']\n").unwrap();
    let initial: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    let pin = initial["plugins"]["reader"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let shared = env.xdg.path().join("home/.agents");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("reference"), "SHARED-REFERENCE-CONTENT").unwrap();
    fs::write(env.ws.path().join("file"), "workspace content").unwrap();
    fs::write(env.ws.path().join(".env"), "ROOT-EXCLUSION-SECRET").unwrap();
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |count| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while seen.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline, "turn did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    };
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    wait_for(2);
    let role = "tool-read={tools=['read']}\n";
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        settings.replace("[plugin.reader]\n", &format!("[plugin.reader]\n{role}")),
    )
    .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\nsecond\n")
        .unwrap();
    wait_for(4);
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config, settings.replace(role, "")).unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nthird\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let result = |request: usize, id: &str| {
        seen[request].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    for index in [0, 2, 4] {
        assert!(
            seen[index].body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["function"]["name"] == tool)
        );
    }
    assert!(result(1, "root-1").contains("workspace content"));
    assert!(!result(1, "shared-1").contains("SHARED-REFERENCE-CONTENT"));
    assert!(result(1, "shared-1").contains("denied:"));
    assert!(result(3, "shared-2").contains("SHARED-REFERENCE-CONTENT"));
    assert!(!result(3, "excluded").contains("ROOT-EXCLUSION-SECRET"));
    assert!(result(3, "excluded").contains("excluded"));
    assert!(result(5, "root-3").contains("workspace content"));
    assert!(!result(5, "shared-3").contains("SHARED-REFERENCE-CONTENT"));
    assert!(result(5, "shared-3").contains("denied:"));
    assert_eq!(fs::read(artifact).unwrap(), bytes);
    let final_config: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    assert_eq!(
        final_config["plugins"]["reader"]["sha256"]
            .as_str()
            .unwrap(),
        pin
    );
    let audit = records(&env.audit_log());
    let loads: Vec<_> = audit
        .iter()
        .filter(|row| {
            row["args"]["operation"] == "load"
                && row["allow"] == true
                && row["principal"] == "plugin.reader"
        })
        .collect();
    assert_eq!(loads.len(), 3);
    assert!(loads.iter().all(|row| row["args"]["sha256"] == pin));
    assert!(
        env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn standard_search_keeps_credentials_private_and_snapshots_principal_scoped_across_reload() {
    let first = json!({"results":[{"title":"first","url":"https://example.test/first","text":format!("full first page {KEY}")},{"title":"unshown","url":"https://example.test/unshown","text":"must not acquire a number"}]}).to_string();
    let second = json!({"results":[{"title":"second","url":"https://example.test/second","text":"full second page"}]}).to_string();
    let search = HttpServer::new(vec![
        http_reply(200, "Content-Type: application/json\r\n", &first),
        http_reply(200, "Content-Type: application/json\r\n", &second),
    ]);
    let reader = "plugin__reader__websearch";
    let sibling = "plugin__sibling__websearch";
    let calls = [
        ("query", reader, json!({"query":"first","num_results":1})),
        ("unshown", reader, json!({"result":2})),
        ("expand", reader, json!({"result":1})),
        ("sibling", sibling, json!({"result":1})),
        ("different", reader, json!({"query":"second","result":1})),
        ("reuse", reader, json!({"result":1})),
    ];
    let mut responses: Vec<_> = calls
        .iter()
        .map(|(id, tool, args)| sse_response(&openai_sse("", &[(*id, *tool, args.clone())])))
        .collect();
    responses.push(sse_response(&openai_sse("phase one done", &[])));
    responses.push(sse_response(&openai_sse(
        "",
        &[("revoked", reader, json!({"result":1}))],
    )));
    responses.push(sse_response(&openai_sse("done", &[])));
    let (base, seen) = serve(responses);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let bytes = standard_component("websearch");
    let grant = format!("{{host='127.0.0.1',scheme='http',port={}}}", search.port);
    let model_port: u16 = base
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let other = format!("{{host='127.0.0.1',scheme='http',port={model_port}}}");
    let mut settings: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    let reach: toml::Table = format!("net=[{grant},{other}]").parse().unwrap();
    settings["agent"]
        .as_table_mut()
        .unwrap()
        .insert("net".into(), reach["net"].clone());
    settings["providers"]["mock"]
        .as_table_mut()
        .unwrap()
        .insert("search-url".into(), format!("{}/search", search.url).into());
    fs::write(&config, toml::to_string(&settings).unwrap()).unwrap();
    plugin_fixture::configure(&config, &bytes, &format!("tool={{}}\nnet=[{grant}]"));
    let root = config.parent().unwrap().join("plugins");
    fs::write(
        root.join("reader/plugin.toml"),
        "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','net']\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("sibling")).unwrap();
    fs::write(root.join("sibling/component.wasm"), &bytes).unwrap();
    fs::write(
        root.join("sibling/plugin.toml"),
        "id='sibling'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','net']\n",
    )
    .unwrap();
    let pin = sha256_hex(&bytes);
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config,format!("{settings}\n[plugins.sibling]\nenabled=true\nmanifest='sibling/plugin.toml'\nsha256='{pin}'\n[plugin.sibling]\ntool={{}}\nnet=[{grant}]\n")).unwrap();
    let listing = env.saddle(&["plugin", "list"]);
    assert!(
        text(&listing.stdout)
            .lines()
            .filter(|line| line.starts_with("reader ") || line.starts_with("sibling "))
            .filter(|line| line.contains("ready:"))
            .count()
            == 2,
        "{} {}",
        text(&listing.stdout),
        text(&listing.stderr)
    );
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"phase one\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while seen.lock().unwrap().len() < 7 {
        assert!(Instant::now() < deadline, "search turn did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        settings.replace(
            &format!("[plugin.reader]\ntool={{}}\nnet=[{grant}]"),
            &format!("[plugin.reader]\ntool={{}}\nnet=[{other}]"),
        ),
    )
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nphase two\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let content = |index: usize, id: &str| {
        seen[index].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        content(1, "query").contains("1. first"),
        "{}\nstderr: {}",
        content(1, "query"),
        text(&out.stderr)
    );
    assert!(content(2, "unshown").contains("returned 1"));
    assert!(content(3, "expand").contains("full first page"));
    assert!(content(4, "sibling").contains("no search to expand"));
    assert!(content(5, "different").contains("full second page"));
    assert!(content(6, "reuse").contains("full second page"));
    assert!(content(8, "revoked").contains("denied:"));
    for (index, (id, _, _)) in calls.iter().enumerate() {
        assert!(!content(index + 1, id).contains(KEY));
    }
    let requests = search.seen.lock().unwrap();
    assert_eq!(requests.len(), 2, "expansions must not make more requests");
    assert!(
        requests
            .iter()
            .all(|request| request.contains(&format!("Bearer {KEY}"))),
        "{requests:?}"
    );
    let audit = fs::read_to_string(env.audit_log()).unwrap();
    assert!(!audit.contains(KEY));
    assert!(
        records(&env.audit_log())
            .iter()
            .any(|row| row["principal"] == "plugin.reader"
                && row["scope"] == "net"
                && row["args"]["call_id"].is_string())
    );
    assert_eq!(fs::read(root.join("reader/component.wasm")).unwrap(), bytes);
    assert!(
        env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn one_writer_artifact_changes_resource_budgets_on_reload_without_changing_authority() {
    let content = "x".repeat(70 * 1024);
    let mut responses = Vec::new();
    for turn in 0..3 {
        responses.push(sse_response(&openai_sse(
            "",
            &[(
                &format!("budget-{turn}"),
                "plugin__reader__write",
                json!({"path":"large", "content":content}),
            )],
        )));
        responses.push(sse_response(&openai_sse("done", &[])));
    }
    let (base, seen) = serve(responses);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let component = "write";
    let bytes = standard_component(component);
    plugin_fixture::configure(
        &config,
        &bytes,
        "tool={}\nfs-read=[{root='workspace'}]\nfs-write=[{root='workspace',exclude=['private']}]\n",
    );
    fs::write(
        config.parent().unwrap().join("plugins/reader/plugin.toml"),
        "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','fs-read','fs-write']\n",
    )
    .unwrap();
    let original = format!(
        "{}\n[compaction]\nauto=false\nbackground=false\nidle=false\n",
        fs::read_to_string(&config).unwrap()
    );
    fs::write(
        &config,
        format!("{original}\n[tool-limits]\ndiff-present-bytes=1024\n"),
    )
    .unwrap();
    let pin = sha256_hex(&bytes);
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let output_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let error_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let wait_for = |count| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while seen.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline, "turn did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    };
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    wait_for(2);
    assert!(!env.ws.path().join("large").exists());
    fs::write(&config, format!("{original}\n[tool-limits]\nplugin-input-bytes=131072\nmutation-bytes=131072\ndiff-present-bytes=1024\n")).unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\nsecond\n")
        .unwrap();
    wait_for(4);
    assert_eq!(
        fs::read_to_string(env.ws.path().join("large")).unwrap(),
        content
    );
    fs::remove_file(env.ws.path().join("large")).unwrap();
    fs::write(&config, format!("{original}\n[tool-limits]\nplugin-input-bytes=131072\nmutation-bytes=65536\ndiff-present-bytes=1024\n")).unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nthird\n/quit\n")
        .unwrap();
    let status = child.wait().unwrap();
    let out = Output {
        status,
        stdout: output_reader.join().unwrap(),
        stderr: error_reader.join().unwrap(),
    };
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.ws.path().join("large").exists());
    assert_eq!(
        fs::read(
            config
                .parent()
                .unwrap()
                .join("plugins/reader/component.wasm")
        )
        .unwrap(),
        bytes
    );
    let final_config: toml::Table = fs::read_to_string(config).unwrap().parse().unwrap();
    assert_eq!(
        final_config["plugins"]["reader"]["sha256"]
            .as_str()
            .unwrap(),
        pin
    );
    let seen = seen.lock().unwrap();
    for turn in 0..3 {
        let result = seen[turn * 2 + 1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == format!("budget-{turn}"))
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert_eq!(result.contains("wrote large"), turn == 1, "{result}");
        if turn == 0 {
            assert!(result.contains("65536"), "{result}");
        }
        if turn == 2 {
            assert!(result.contains("configured"), "{result}");
        }
    }
}

#[test]
fn one_compiled_writer_changes_write_permissions_at_runtime_without_repinning() {
    writer_runtime_case(false);
    writer_runtime_case(true);
}

fn writer_runtime_case(external: bool) {
    let outside = TempDir::new().unwrap();
    let path = if external {
        outside.path().join("file").display().to_string()
    } else {
        "file".into()
    };
    let tool = "plugin__reader__write";
    let mut responses = Vec::new();
    for turn in 0..3 {
        let id = format!("write-{turn}");
        responses.push(sse_response(&openai_sse(
            "",
            &[(
                &id,
                tool,
                json!({"path":path,"content":format!("turn {turn}")}),
            )],
        )));
        responses.push(sse_response(&openai_sse("done", &[])));
    }
    let (base, seen) = serve(responses);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    let component = "write";
    let bytes = standard_component(component);
    plugin_fixture::configure(
        &config,
        &bytes,
        if external {
            "tool={}\nfs-read=[{root='workspace'}]\ntool-read={tools=['read']}"
        } else {
            "tool={}\nfs-read=[{root='workspace'}]"
        },
    );
    fs::write(config.parent().unwrap().join("plugins/reader/plugin.toml"), "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','fs-read','fs-write','tool-read','tool-write']\n").unwrap();
    if external {
        let settings = fs::read_to_string(&config).unwrap();
        fs::write(&config, format!("{settings}\n[sandbox]\ntools-defaults=false\nwrite=[{{path={:?}, tools=['write','read']}}]\n", outside.path().display().to_string())).unwrap();
    }
    let target = if external {
        outside.path().join("file")
    } else {
        env.ws.path().join("file")
    };
    let initial: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    let pin = initial["plugins"]["reader"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::write(target.clone(), "original").unwrap();
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_for = |count| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while seen.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline, "turn did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    };
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    wait_for(2);
    assert_eq!(fs::read_to_string(target.clone()).unwrap(), "original");
    let grant = if external {
        "tool-write={tools=['write']}\n"
    } else {
        "fs-write=[{root='workspace'}]\n"
    };
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        settings.replace("[plugin.reader]\n", &format!("[plugin.reader]\n{grant}")),
    )
    .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/reload\nsecond\n")
        .unwrap();
    wait_for(4);
    assert_eq!(fs::read_to_string(target.clone()).unwrap(), "turn 1");
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        settings.replace(&format!("[plugin.reader]\n{grant}"), "[plugin.reader]\n"),
    )
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nthird\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let results: Vec<Value> = text(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row["type"] == "result")
        .collect();
    assert!(results.iter().any(|row| {
        row["diff"]
            .as_str()
            .is_some_and(|diff| diff.contains("+1 turn 1"))
    }));
    assert_eq!(fs::read_to_string(target.clone()).unwrap(), "turn 1");
    assert_eq!(
        fs::read(
            config
                .parent()
                .unwrap()
                .join("plugins/reader/component.wasm")
        )
        .unwrap(),
        bytes
    );
    let final_config: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    assert_eq!(
        final_config["plugins"]["reader"]["sha256"]
            .as_str()
            .unwrap(),
        pin
    );
    let seen = seen.lock().unwrap();
    for turn in 0..3 {
        assert!(
            seen[turn * 2].body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["function"]["name"] == tool)
        );
        let result = seen[turn * 2 + 1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| {
                message["role"] == "tool" && message["tool_call_id"] == format!("write-{turn}")
            })
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            result.contains(&format!("wrote {path}")),
            turn == 1,
            "{result}"
        );
        if turn != 1 {
            assert!(result.contains("denied:"), "{result}");
        }
    }
    let audit = records(&env.audit_log());
    assert!(
        audit
            .iter()
            .filter(|row| row["args"]["operation"] == "load"
                && row["allow"] == true
                && row["principal"] == "plugin.reader")
            .all(|row| row["args"]["sha256"] == pin)
    );
    assert!(
        env.saddle(&["audit", "verify", env.audit_log().to_str().unwrap()])
            .status
            .success()
    );
}

#[test]
fn reloading_managed_paths_revokes_targets_even_when_the_plugin_stays_loaded() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[("first", "plugin__reader__reader", json!({}))],
        )),
        sse_response(&openai_sse("first done", &[])),
        sse_response(&openai_sse(
            "",
            &[("second", "plugin__reader__reader", json!({}))],
        )),
        sse_response(&openai_sse("second done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    plugin_fixture::configure(
        &config,
        &plugin_fixture::tool_range_reader("sandbox-1", "linked", 0, 128),
        "tool={}\ntool-read={tools=['read']}",
    );
    fs::write(
        config.parent().unwrap().join("plugins/reader/plugin.toml"),
        "id='reader'\nversion='0.1.0'\ncomponent='component.wasm'\nscopes=['tool','tool-read']\n",
    )
    .unwrap();
    let shared = env.xdg.path().join("home/.agents");
    let external = env.xdg.path().join("external");
    fs::create_dir_all(&shared).unwrap();
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("reference"), "before reload").unwrap();
    symlink(external.join("reference"), shared.join("linked")).unwrap();
    let declaration = format!(
        "read=[{{path={:?},tools=['read']}}]",
        external.to_str().unwrap()
    );
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{settings}\n[sandbox]\n{declaration}\n")).unwrap();
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "first turn did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(&config, settings.replace(&declaration, "read=[]")).unwrap();
    fs::write(external.join("reference"), "AFTER-REVOCATION-SECRET").unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nsecond\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("AFTER-REVOCATION-SECRET"));
    let seen = seen.lock().unwrap();
    assert!(
        seen[2].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "plugin__reader__reader")
    );
    let messages = seen[3].body["messages"].as_array().unwrap();
    let results: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert!(
        results[0]["content"]
            .as_str()
            .unwrap()
            .contains("before reload")
    );
    assert!(
        !results.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("AFTER-REVOCATION-SECRET")
    );
    assert!(
        records(&env.audit_log())
            .iter()
            .any(|row| row["principal"] == "plugin.reader"
                && row["scope"] == "tool-read"
                && row["allow"] == false)
    );
}

#[test]
fn reloading_revokes_plugin_catalogues_and_denies_stale_model_calls() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse(
            "",
            &[("first", "plugin__reader__reader", json!({}))],
        )),
        sse_response(&openai_sse("first done", &[])),
        sse_response(&openai_sse(
            "",
            &[("stale", "plugin__reader__reader", json!({}))],
        )),
        sse_response(&openai_sse("second done", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let config = env.xdg.path().join("config/saddle/config.toml");
    plugin_fixture::configure(
        &config,
        &plugin_fixture::reader("file"),
        plugin_fixture::GRANTS,
    );
    fs::write(env.ws.path().join("file"), "before reload").unwrap();
    let mut child = env
        .command(&["run", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"first\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "first turn did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    let text = fs::read_to_string(&config).unwrap();
    fs::write(config, text.replace("enabled=true", "enabled=false")).unwrap();
    fs::write(env.ws.path().join("file"), "AFTER-REVOCATION-SECRET").unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/reload\nsecond\n/quit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("AFTER-REVOCATION-SECRET"));
    let seen = seen.lock().unwrap();
    assert!(!seen[2].body["tools"].as_array().unwrap().iter().any(|t| {
        t["function"]["name"]
            .as_str()
            .unwrap()
            .starts_with("plugin__")
    }));
    let result = seen[3].body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(result.starts_with("denied:"), "{result}");
    let rows = records(&env.audit_log());
    assert_eq!(
        rows.iter()
            .filter(|r| r["scope"] == "fs-read" && r["principal"] == "plugin.reader")
            .count(),
        1
    );
}

#[test]
fn the_prompt_and_tool_descriptions_explain_policy_checked_command_networking() {
    let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
    let env = Env::new(Api::Openai, &base);
    env.write_override("\n[agent]\nnet = [{ host = \"registry.example\" }]\n");
    let home = env.xdg.path().join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    fs::write(home.join(".config/prompt\nmetadata"), "fixture").unwrap();
    fs::create_dir_all(home.join("Pictures/comfyui")).unwrap();
    fs::write(home.join("Pictures/comfyui/render.png"), "personal").unwrap();
    let out = env.saddle(&["run", "hi"]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let seen = seen.lock().unwrap();
    let body = &seen[0].body;
    let system = body["messages"][0]["content"].as_str().unwrap();
    if !system.contains("bash is unavailable in this session") {
        let network_fallback = if cfg!(target_os = "macos") {
            "If the network relay cannot start"
        } else {
            "If the network namespace or relay cannot start"
        };
        for required in [
            "proxy checked against the same net grants as fetch",
            "builds may download dependencies",
            network_fallback,
            "commands run with no network instead",
            "A command inherits its delegated filesystem roots",
        ] {
            assert!(system.contains(required), "missing {required}: {system}");
        }
    }
    for stale in [
        "Commands run in a sandbox: no network access",
        "Do not try to download packages",
        "call web services from a command",
    ] {
        assert!(!system.contains(stale), "stale instruction: {system}");
    }

    assert!(
        system.contains("~/.config/prompt\\nmetadata"),
        "effective include paths are JSON quoted"
    );
    assert!(
        !system.contains("prompt\nmetadata"),
        "filenames cannot introduce prompt structure"
    );
    assert!(!system.contains("Pictures/comfyui"));
    assert!(!system.contains("your home directory with the credential stores left out"));

    let tools = body["tools"].as_array().unwrap();
    let description = |name: &str| {
        tools
            .iter()
            .find(|t| t["function"]["name"] == name)
            .unwrap()["function"]["description"]
            .as_str()
            .unwrap()
    };
    let bash = description("bash");
    assert!(bash.contains("policy proxy"), "{bash}");
    assert!(bash.contains("plugin's runtime grants"), "{bash}");
    assert!(bash.contains("falls back to none"), "{bash}");
    assert!(!bash.contains("sandbox: no network"), "{bash}");
    assert!(
        !bash.contains("files limited to the granted roots"),
        "{bash}"
    );

    let fetch = description("fetch");
    assert!(fetch.contains("delegated net grants"), "{fetch}");
    assert!(!fetch.contains("never has network access"), "{fetch}");
}

#[test]
fn the_prompt_describes_the_granted_launch_profiles_and_no_others() {
    let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
    let env = Env::new(Api::Openai, &base);
    let config_path = env.xdg.path().join("config/saddle/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(
        "\n[launch-profiles.gh]\nexecutable = \"/usr/bin/gh\"\n\
         description = \"GitHub CLI for this repository's issues\"\n\
         [launch-profiles.sim]\nexecutable = \"/usr/bin/true\"\n\
         [launch-profiles.elsewhere]\nexecutable = \"/usr/bin/cat\"\n\
         description = \"a profile no grant names\"\n",
    );
    fs::write(&config_path, config).unwrap();
    env.write_override("\n[agent]\nrun-binary = [{ profile = \"gh\" }, { profile = \"sim\" }]\n");
    let out = env.saddle(&["run", "hi"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let system = seen.lock().unwrap()[0].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        system.contains("The launch profiles your run-binary grant names"),
        "{system}"
    );
    assert!(
        system.contains("gh — GitHub CLI for this repository's issues"),
        "{system}"
    );
    assert!(
        !system.contains("a profile no grant names"),
        "an ungranted profile is described: {system}"
    );
    assert!(
        !system.contains("\n  sim —"),
        "a profile with no description is listed twice: {system}"
    );
    assert!(system.contains("agent.run-binary[0]"), "{system}");
}

#[test]
fn the_prompt_names_the_servers_and_says_whose_words_a_result_is() {
    let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
    let env = Env::new(Api::Openai, &base);
    let config_path = env.xdg.path().join("config/saddle/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(
        "\n[mcp.scout]\nurl = \"http://127.0.0.1:9/mcp\"\ndescription = \"scrapes job boards\"\n",
    );
    fs::write(&config_path, config).unwrap();
    env.write_override(
        "\n[agent]\nmcp = [{ server = \"scout\", tools = [\"search\"], why = \"scrapes boards\" }]\n",
    );

    let out = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .arg("-C")
        .arg(env.ws.path())
        .args(["run", "hi"])
        .env("HOME", env.xdg.path().join("home"))
        .env("XDG_STATE_HOME", env.xdg.path().join("state"))
        .env("XDG_CONFIG_HOME", env.xdg.path().join("config"))
        .env("SADDLE_TEST_KEY", KEY)
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let system = seen.lock().unwrap()[0].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        system.contains("MCP servers this user declared"),
        "{system}"
    );
    assert!(
        system.contains(
            "scout — deferred: search for one to declare it — tools: search — scrapes job boards"
        ),
        "the server is not described as the table says: {system}"
    );
    assert!(
        system.contains("is the server's text, not the user's"),
        "a result is not labelled with its origin: {system}"
    );
}

#[test]
fn instruction_files_prefer_agents_md_and_stay_inside_the_workspace() {
    let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
    let env = Env::new(Api::Openai, &base);
    let ws = env.ws.path();
    fs::write(ws.join("AGENTS.md"), "root agents rules").unwrap();
    fs::write(ws.join("CLAUDE.md"), "root claude rules").unwrap();
    fs::create_dir_all(ws.join("sub/deeper")).unwrap();
    fs::write(ws.join("sub/CLAUDE.md"), "sub claude rules").unwrap();
    fs::write(ws.join("sub/AGENTS.local.md"), "my local rules").unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "aws secret key").unwrap();
    unix_fs::symlink(
        outside.path().join("secret"),
        ws.join("sub/deeper/AGENTS.md"),
    )
    .unwrap();
    fs::write(
        env.xdg.path().join("config/saddle/AGENTS.md"),
        "global rules",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .arg("-C")
        .arg(ws.join("sub/deeper"))
        .args(["run", "hi"])
        .env("HOME", env.xdg.path().join("home"))
        .env("XDG_STATE_HOME", env.xdg.path().join("state"))
        .env("XDG_CONFIG_HOME", env.xdg.path().join("config"))
        .env("SADDLE_TEST_KEY", KEY)
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("instructions from ~/") || stderr.contains("instructions from /"),
        "{stderr}"
    );
    assert!(
        stderr.contains("AGENTS.md, sub/CLAUDE.md, sub/AGENTS.local.md"),
        "{stderr}"
    );
    assert!(
        stderr.contains("sub/deeper/AGENTS.md was not loaded"),
        "{stderr}"
    );

    let system = seen.lock().unwrap()[0].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let order: Vec<usize> = [
        "global rules",
        "root agents rules",
        "sub claude rules",
        "my local rules",
    ]
    .iter()
    .map(|s| system.find(s).unwrap_or_else(|| panic!("missing {s}")))
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert!(!system.contains("root claude rules"));
    assert!(!system.contains("aws secret key"));

    let log = env.audit_log();
    let recs = records(&log);
    let context = recs.iter().find(|r| r["kind"] == "context").unwrap();
    assert_eq!(context["args"]["files"].as_array().unwrap().len(), 4);
}

#[test]
fn instruction_file_names_are_presented_as_the_workspace_configures() {
    for (setting, expected, unwanted) in [
        (
            "\"Project rules\"",
            "<instructions file=\"Project rules\">\nroot agents rules\n</instructions>",
            "<instructions file=\"AGENTS.md\">",
        ),
        (
            "false",
            "<instructions>\nroot agents rules\n</instructions>",
            "<instructions file=",
        ),
        (
            "true",
            "<instructions file=\"AGENTS.md\">\nroot agents rules\n</instructions>",
            "<instructions>",
        ),
    ] {
        let (base, seen) = serve(vec![sse_response(&openai_sse("ok", &[]))]);
        let env = Env::new(Api::Openai, &base);
        fs::write(env.ws.path().join("AGENTS.md"), "root agents rules").unwrap();
        env.write_override(&format!("[context]\nfile-name = {setting}\n"));

        let out = env.saddle(&["run", "hi"]);
        let stderr = text(&out.stderr);
        assert!(out.status.success(), "{setting}: {stderr}");
        let seen = seen.lock().unwrap();
        let system = seen[0].body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains(expected), "{setting}: {system}");
        assert!(!system.contains(unwanted), "{setting}: {system}");
    }
}

#[test]
fn json_mode_is_one_object_per_line_on_stdout_and_usable_without_prose() {
    let (base, _seen) = serve(vec![
        sse_response(&openai_sse("Looking.", &[("t1", "ls", json!({}))])),
        sse_response(&openai_sse("Done.", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    fs::write(env.ws.path().join("note.txt"), "hi\n").unwrap();
    let out = env.saddle(&["run", "--json", "look around"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}{}", stdout, text(&out.stderr));

    let events: Vec<Value> = stdout
        .lines()
        .map(|l| {
            serde_json::from_str(l)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l:?}"))
        })
        .collect();
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"session"), "{kinds:?}");
    assert!(kinds.contains(&"text"), "{kinds:?}");
    assert!(kinds.contains(&"call"), "{kinds:?}");
    assert!(kinds.contains(&"result"), "{kinds:?}");
    assert!(kinds.contains(&"reply"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"turn_end"), "{kinds:?}");

    let call = events.iter().find(|e| e["type"] == "call").unwrap();
    assert_eq!(call["name"], "ls");
    let result = events.iter().find(|e| e["type"] == "result").unwrap();
    assert_eq!(result["ok"], true);
    assert!(result["content"].as_str().unwrap().contains("note.txt"));
    assert_eq!(call["input"], json!({}));
    let end = events.last().unwrap();
    assert_eq!(end["end"], "answered");
}

#[test]
fn a_cache_miss_is_told_to_the_user_and_never_to_the_model() {
    let (base, seen) = serve(vec![
        sse_response(&openai_sse_usage(
            "",
            &[("t1", "ls", json!({}))],
            100,
            Some(50),
        )),
        sse_response(&openai_sse_usage("Done.", &[], 10_000, Some(0))),
    ]);
    let env = Env::new(Api::Openai, &base);
    let out = env.saddle(&["run", "look around"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("cache miss: 10.0k tokens read at full price"),
        "the user is told: {stderr}"
    );
    let sent = seen.lock().unwrap()[1].body.to_string();
    assert!(
        !sent.contains("cache miss"),
        "the model is not told: {sent}"
    );
}

#[test]
fn search_tools_follow_the_policy_and_edits_keep_their_diff_out_of_the_request() {
    let calls = [
        ("g", "grep", json!({"pattern": "SECRET|fn main"})),
        ("f", "find", json!({"pattern": "*.rs"})),
        ("l", "ls", json!({})),
        (
            "e",
            "edit",
            json!({"path": "src/main.rs", "old": "fn main() {}", "new": "fn main() {\n    run();\n}"}),
        ),
    ];
    let (base, seen) = serve(vec![
        sse_response(&openai_sse("", &calls)),
        sse_response(&openai_sse("Done.", &[])),
    ]);
    let env = Env::new(Api::Openai, &base);
    let ws = env.ws.path();
    env.write_override(
        r#"version = 1

[agent]
fs-read = [{ root = "workspace", exclude = [".env*"], why = "reads the repo" }]
"#,
    );
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join("target")).unwrap();
    fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(ws.join("target/gen.rs"), "fn main() {}\n").unwrap();
    fs::write(ws.join(".gitignore"), "target/\n").unwrap();
    fs::write(ws.join(".env"), "SECRET=hunter2\n").unwrap();

    let out = env.saddle(&["run", "look around"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let seen = seen.lock().unwrap();
    let results: Vec<String> = seen[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| tool_text(m["content"].as_str().unwrap()).to_owned())
        .collect();
    let [grep, find, ls, edit] = &results[..] else {
        panic!("{results:?}")
    };
    assert!(grep.starts_with("src/main.rs:1: fn main() {}"), "{grep}");
    assert!(
        !grep.contains("hunter2") && !grep.contains("target/"),
        "{grep}"
    );
    assert!(grep.contains("paths skipped by policy"), "{grep}");
    assert_eq!(find.lines().next(), Some("src/main.rs"), "{find}");
    assert!(!find.contains("target"), "{find}");
    assert!(
        ls.contains("src/") && ls.contains(".gitignore") && !ls.contains(".env\n"),
        "{ls}"
    );
    assert_eq!(edit, "edited src/main.rs at line 1");
    assert!(!seen[1].body.to_string().contains("\"diff\""));

    let db = env.xdg.path().join("state/saddle/sessions.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    let saved: String = conn
        .query_row(
            "SELECT body FROM nodes WHERE kind = 'item' AND body LIKE '%diff%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        saved.contains(
            r#""diff":" 0 src/main.rs\n-1 fn main() {}\n+1 fn main() {\n+2     run();\n+3 }\n""#
        ),
        "{saved}"
    );
}

#[test]
fn a_shared_bang_command_carries_no_plugin_frame() {
    let api = Api::Openai;
    let (base, seen) = serve(vec![sse_response(&api.reply("noted", &[]))]);
    let env = Env::new(api, &base);
    let mut child = env
        .command(&["run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"!printf shared-marker\nand then this\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let mut sent = String::new();
    strings(&seen[0].body, &mut sent);
    let start = sent
        .find("I ran a command in the workspace:")
        .unwrap_or_else(|| panic!("{sent}"));
    let turn = &sent[start..];
    let end = turn
        .find("and then this")
        .expect("the next prompt follows it");
    assert!(turn[..end].contains("$ printf shared-marker"), "{turn}");
    assert!(turn[..end].contains("shared-marker"), "{turn}");
    assert!(!turn[..end].contains("<plugin-output-"), "{}", &turn[..end]);

    let conn = Connection::open(env.xdg.path().join("state/saddle/sessions.db")).unwrap();
    let saved: Vec<String> = conn
        .prepare("SELECT body FROM nodes WHERE kind = 'item'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let shared = saved
        .iter()
        .find(|body| body.contains("shared-marker"))
        .unwrap_or_else(|| panic!("{saved:?}"));
    assert!(
        shared.contains("I ran a command in the workspace:\\n$ printf shared-marker\\n"),
        "{shared}"
    );
    assert!(!shared.contains("<plugin-output-"), "{shared}");
    assert!(shared.starts_with("{\"user\":"), "{shared}");
}

struct LitellmMock {
    base: String,
    gets: Arc<Mutex<Vec<String>>>,
    posts: Arc<Mutex<Vec<Seen>>>,
}

fn serve_litellm(post_responses: Vec<String>) -> LitellmMock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let gets = Arc::new(Mutex::new(Vec::new()));
    let posts = Arc::new(Mutex::new(Vec::new()));
    let gets_bg = gets.clone();
    let posts_bg = posts.clone();
    thread::spawn(move || {
        let mut remaining = post_responses.into_iter();
        while let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line.to_ascii_lowercase());
            }
            if head.is_empty() {
                continue;
            }
            let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
            if head.starts_with("get ") {
                gets_bg.lock().unwrap().push(path.clone());
                let payload = match path.as_str() {
                    "/v1/model/info" => json!({
                        "data": [
                            {
                                "model_name": "corp-fast",
                                "litellm_params": { "model": "anthropic/claude-sonnet-5" },
                                "model_info": {
                                    "max_input_tokens": 200_000,
                                    "input_cost_per_token": 0.000003,
                                    "output_cost_per_token": 0.000015,
                                    "cache_read_input_token_cost": 0.0000003,
                                    "cache_creation_input_token_cost": 0.00000375,
                                    "mode": "chat"
                                }
                            },
                            {
                                "model_name": "text-embedding-3-small",
                                "litellm_params": { "model": "openai/text-embedding-3-small" },
                                "model_info": { "max_input_tokens": 8192, "mode": "embedding" }
                            }
                        ]
                    }),
                    "/v1/models" => json!({
                        "data": [
                            { "id": "corp-fast", "object": "model", "created": 10 }
                        ]
                    }),
                    "/key/info" => json!({
                        "key": "sk-litellm",
                        "info": {
                            "spend": 12.5,
                            "max_budget": 100.0,
                            "budget_reset_at": "2026-12-01T00:00:00Z"
                        }
                    }),
                    other => panic!("unexpected GET {other}"),
                };
                stream
                    .write_all(error_response("200 OK", None, &payload).as_bytes())
                    .unwrap();
                continue;
            }
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse::<usize>().unwrap())
                .expect("request has content-length");
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            posts_bg.lock().unwrap().push(Seen {
                head,
                body: serde_json::from_slice(&body).unwrap(),
            });
            let Some(response) = remaining.next() else {
                break;
            };
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    LitellmMock { base, gets, posts }
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("{name}:");
    head.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
}

#[test]
fn litellm_openai_proxy_sends_session_and_request_headers_and_caches_by_underlying_model() {
    let first = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"model":"corp-fast","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read","arguments":"{\"path\":\"note.txt\"}"}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":2000,"completion_tokens":50,"prompt_tokens_details":{"cached_tokens":0,"cache_creation_tokens":1800},"cache_creation_input_tokens":1800,"cost":0.008}})
    );
    let second = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"model":"corp-fast","choices":[{"index":0,"delta":{"content":"read it"}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":2100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":1800},"cache_read_input_tokens":1800,"cost":0.0017}})
    );
    let mock = serve_litellm(vec![sse_response(&first), sse_response(&second)]);

    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("note.txt"), "hello litellm\n").unwrap();
    let xdg = TempDir::new().unwrap();
    let cfg_dir = xdg.path().join("config/saddle");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(xdg.path().join("state/saddle")).unwrap();
    fs::create_dir_all(xdg.path().join("home")).unwrap();
    let policy: toml::Table = POLICY.parse().unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!(
            r#"provider = "litellm"
{agent}
{tools}

[providers.litellm]
base-url = "{base}/v1"
model = "corp-fast"
cache-retention = "long"

[providers.litellm.litellm]
tags = ["team-a", "saddle"]
end-user = "alice"
metadata = {{ project = "demo" }}
"#,
            agent = toml::to_string(&json!({"agent": policy["agent"]})).unwrap(),
            tools = saddle_standard::DEFAULT_PROFILES,
            base = mock.base
        ),
    )
    .unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .args(["run", "--json", "read note.txt"])
        .current_dir(workspace.path())
        .env("XDG_CONFIG_HOME", xdg.path().join("config"))
        .env("XDG_STATE_HOME", xdg.path().join("state"))
        .env("HOME", xdg.path().join("home"))
        .env("LITELLM_API_KEY", "sk-litellm-test")
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run.stderr));
    let out = text(&run.stdout);
    assert!(out.contains("read it"), "{out}");

    let gets = mock.gets.lock().unwrap().clone();
    assert!(gets.contains(&"/v1/model/info".to_owned()), "{gets:?}");
    assert!(gets.contains(&"/v1/models".to_owned()), "{gets:?}");

    let posts = mock.posts.lock().unwrap();
    assert_eq!(posts.len(), 2);
    let sess0 = header_value(&posts[0].head, "x-litellm-session-id").unwrap();
    let sess1 = header_value(&posts[1].head, "x-litellm-session-id").unwrap();
    assert!(!sess0.is_empty());
    assert_eq!(sess0, sess1, "session id stays stable across turns");
    assert_eq!(
        header_value(&posts[0].head, "x-saddle-session-id"),
        Some(sess0)
    );
    assert_eq!(header_value(&posts[0].head, "session-id"), Some(sess0));
    assert_eq!(
        header_value(&posts[0].head, "x-client-request-id"),
        Some(sess0)
    );
    assert_eq!(
        header_value(&posts[0].head, "x-litellm-trace-id"),
        Some(sess0)
    );
    assert_eq!(
        header_value(&posts[1].head, "x-litellm-trace-id"),
        Some(sess1)
    );
    let req0 = header_value(&posts[0].head, "x-request-id").unwrap();
    let req1 = header_value(&posts[1].head, "x-request-id").unwrap();
    assert_ne!(req0, req1, "each request gets its own x-request-id");
    assert_eq!(
        header_value(&posts[0].head, "x-litellm-tags"),
        Some("team-a,saddle")
    );
    assert_eq!(
        header_value(&posts[0].head, "x-litellm-end-user-id"),
        Some("alice")
    );
    assert_eq!(
        header_value(&posts[0].head, "x-litellm-include-cost-in-streaming-usage"),
        Some("true")
    );
    let meta: Value = serde_json::from_str(
        header_value(&posts[0].head, "x-litellm-spend-logs-metadata").unwrap(),
    )
    .unwrap();
    assert_eq!(meta["client"], "saddle");
    assert_eq!(meta["project"], "demo");
    assert_eq!(meta["session_id"], sess0);

    assert!(posts[0].body.get("prompt_cache_key").is_none());
    assert_eq!(
        posts[0].body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    let last_msg = posts[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(last_msg["role"], "tool");
    assert_eq!(
        last_msg["content"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );

    let check = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .args(["check"])
        .current_dir(workspace.path())
        .env("XDG_CONFIG_HOME", xdg.path().join("config"))
        .env("XDG_STATE_HOME", xdg.path().join("state"))
        .env("HOME", xdg.path().join("home"))
        .env("LITELLM_API_KEY", "sk-litellm-test")
        .output()
        .unwrap();
    assert!(check.status.success(), "{}", text(&check.stderr));
    let report = text(&check.stdout);
    assert!(report.contains("200000 tokens"), "{report}");
    assert!(report.contains("$3.00 in, $15.00 out"), "{report}");
    assert!(
        report.contains("LiteLLM session and request headers"),
        "{report}"
    );
    assert!(report.contains("88% of the plan left"), "{report}");
    assert!(report.contains("87.50 credits left"), "{report}");
    assert!(report.contains("12.5000 spent"), "{report}");
}

#[test]
fn litellm_anthropic_endpoint_normalizes_v1_and_reports_call_id_on_errors() {
    let ok_stream = [
        json!({"type":"message_start","message":{"model":"corp-fast","usage":{"input_tokens":50,"output_tokens":1,"cache_read_input_tokens":1500}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"via messages"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12,"cost":0.00075}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect::<String>();
    let err_body = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "Budget has been exceeded! Key=demo",
            "litellm_error_type": "budget_exceeded"
        }
    })
    .to_string();
    let err_resp = format!(
        "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nx-litellm-call-id: call-xyz-999\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        err_body.len(),
        err_body
    );
    let mock = serve_litellm(vec![sse_response(&ok_stream), err_resp]);

    let workspace = TempDir::new().unwrap();
    let xdg = TempDir::new().unwrap();
    let cfg_dir = xdg.path().join("config/saddle");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(xdg.path().join("state/saddle")).unwrap();
    fs::create_dir_all(xdg.path().join("home")).unwrap();
    let policy: toml::Table = POLICY.parse().unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!(
            r#"provider = "litellm"
{agent}
{tools}

[providers.litellm]
api = "anthropic"
base-url = "{base}/v1"
model = "corp-fast"
"#,
            agent = toml::to_string(&json!({"agent": policy["agent"]})).unwrap(),
            tools = saddle_standard::DEFAULT_PROFILES,
            base = mock.base
        ),
    )
    .unwrap();

    let first = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .args(["run", "--json", "hello"])
        .current_dir(workspace.path())
        .env("XDG_CONFIG_HOME", xdg.path().join("config"))
        .env("XDG_STATE_HOME", xdg.path().join("state"))
        .env("HOME", xdg.path().join("home"))
        .env("LITELLM_API_KEY", "sk-litellm-test")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", text(&first.stderr));
    assert!(text(&first.stdout).contains("via messages"));

    let failed = Command::new(env!("CARGO_BIN_EXE_saddle"))
        .args(["run", "over budget"])
        .current_dir(workspace.path())
        .env("XDG_CONFIG_HOME", xdg.path().join("config"))
        .env("XDG_STATE_HOME", xdg.path().join("state"))
        .env("HOME", xdg.path().join("home"))
        .env("LITELLM_API_KEY", "sk-litellm-test")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let stderr = text(&failed.stderr);
    let stdout = text(&failed.stdout);
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("call-xyz-999"),
        "expected LiteLLM call id in failure output: {combined}"
    );
    assert!(combined.contains("Budget has been exceeded"), "{combined}");

    let posts = mock.posts.lock().unwrap();
    assert_eq!(posts.len(), 2);
    assert!(
        posts[0].head.starts_with("post /v1/messages "),
        "base-url with /v1 must not double to /v1/v1/messages: {}",
        posts[0].head
    );
    assert_eq!(
        header_value(&posts[0].head, "anthropic-version"),
        Some("2023-06-01")
    );
    assert!(header_value(&posts[0].head, "x-litellm-session-id").is_some());
    assert_eq!(
        header_value(&posts[0].head, "x-litellm-include-cost-in-streaming-usage"),
        Some("true")
    );
    assert!(posts[0].body.get("cache_control").is_none());
    assert_eq!(
        posts[0].body["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
}

#[test]
fn run_binary_background_host_task_is_managed_by_tasks_and_cancelled() {
    let sleep_bin = if cfg!(target_os = "macos") {
        "/bin/sleep"
    } else {
        "/usr/bin/sleep"
    };
    let (base, seen) = serve_dynamic(4, move |index, body| match index {
        0 => sse_response(&openai_sse(
            "",
            &[(
                "c1",
                "run_binary",
                json!({
                    "profile": "sleeper",
                    "argv": ["30"],
                    "background": true,
                    "no_timeout": true,
                    "wake": false
                }),
            )],
        )),
        1 => sse_response(&openai_sse(
            "",
            &[("c2", "tasks", json!({"action": "list"}))],
        )),
        2 => {
            let mut text = String::new();
            strings(body, &mut text);
            let task_id = text
                .split_whitespace()
                .find(|word| word.starts_with("task-"))
                .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
                .expect("task id in list output")
                .to_owned();
            sse_response(&openai_sse(
                "",
                &[(
                    "c3",
                    "tasks",
                    json!({"action": "cancel", "task_id": task_id}),
                )],
            ))
        }
        _ => sse_response(&openai_sse("cancelled background launch", &[])),
    });

    let env = Env::new(Api::Openai, &base);
    let cfg_path = env.xdg.path().join("config/saddle/config.toml");
    let existing = fs::read_to_string(&cfg_path).unwrap();
    let mut table: toml::Table = existing.parse().unwrap();
    table["agent"].as_table_mut().unwrap().insert(
        "run-binary".into(),
        toml::Value::try_from(json!([{"profile": "sleeper"}])).unwrap(),
    );
    table.insert(
        "launch-profiles".into(),
        toml::Value::try_from(json!({
            "sleeper": {
                "executable": sleep_bin,
                "execution": "host"
            }
        }))
        .unwrap(),
    );
    fs::write(&cfg_path, toml::to_string(&table).unwrap()).unwrap();

    let out = env.saddle(&["run", "--json", "start and cancel sleeper"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("cancelled background launch"), "{stdout}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    let mut third_body = String::new();
    strings(&seen[2].body, &mut third_body);
    assert!(
        third_body.contains("running"),
        "background launch should appear running in tasks list: {third_body}"
    );
    let mut fourth_body = String::new();
    strings(&seen[3].body, &mut fourth_body);
    assert!(
        fourth_body.contains("cancelled"),
        "tasks cancel should stop the background launch: {fourth_body}"
    );
}
