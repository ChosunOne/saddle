use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};

use anyhow::{Context, Result, bail};
use saddle_cap::{Principal, Scope};
use saddle_policy::{Kind, audit::sha256_hex};
use serde_json::{Value, from_slice, json, to_writer};

use crate::session::Session;
use crate::tools;

const SUPPORTED: &[&str] = &[
    "read", "ls", "find", "grep", "write", "edit", "patch", "decide",
];
const PROTOCOL: &str = "2025-06-18";

pub fn serve(
    session: &mut Session,
    selected: &[String],
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let loaded = session.plugins.definitions();
    let mut catalog = BTreeMap::new();
    for name in selected {
        if !SUPPORTED.contains(&name.as_str()) {
            bail!("tool {name:?} is not supported by the stdio bridge");
        }
        let def = loaded
            .iter()
            .find(|def| def.name == *name)
            .with_context(|| format!("tool {name:?} is not enabled in this workspace"))?;
        catalog.insert(
            name.clone(),
            json!({"name":def.name,"description":def.description,"inputSchema":def.schema}),
        );
    }
    let limit = session.setup.tool_limits.plugin_input_bytes;
    let mut line = Vec::new();
    let mut initialized = false;
    loop {
        line.clear();
        let frame_limit = limit.saturating_add(session.setup.tool_limits.metadata_bytes) as u64;
        if (&mut input)
            .take(frame_limit.saturating_add(1))
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > frame_limit {
            bail!("mcp stdio message exceeds configured input limit");
        }
        let reply = match from_slice::<Value>(&line) {
            Ok(message) => handle(session, &catalog, &mut initialized, limit, &message)?,
            Err(_) => Some(error(&Value::Null, -32700, "parse error")),
        };
        if let Some(reply) = reply {
            to_writer(&mut output, &reply)?;
            writeln!(output)?;
            output.flush()?;
        }
    }
}

fn handle(
    session: &mut Session,
    catalog: &BTreeMap<String, Value>,
    initialized: &mut bool,
    limit: usize,
    message: &Value,
) -> Result<Option<Value>> {
    let id = &message["id"];
    let Some(method) = message["method"]
        .as_str()
        .filter(|_| message["jsonrpc"] == "2.0")
    else {
        return Ok(Some(error(id, -32600, "invalid request")));
    };
    let Some(id) = message.get("id") else {
        return Ok(None);
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Ok(Some(error(&Value::Null, -32600, "invalid request id")));
    }
    let params = &message["params"];
    let result = match method {
        "initialize" if !*initialized => {
            let Some(version) = params["protocolVersion"].as_str() else {
                return Ok(Some(error(id, -32602, "missing protocol version")));
            };
            let version = if matches!(version, "2024-11-05" | "2025-03-26" | PROTOCOL) {
                version
            } else {
                PROTOCOL
            };
            *initialized = true;
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"saddle","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        _ if !*initialized => return Ok(Some(error(id, -32000, "server not initialized"))),
        "tools/list" => json!({"tools":catalog.values().collect::<Vec<_>>()}),
        "tools/call" => {
            let empty = json!({});
            let args = params.get("arguments").unwrap_or(&empty);
            let args_json = args.to_string();
            let name = params["name"].as_str().filter(|n| catalog.contains_key(*n));
            let reason = if name.is_none() {
                Some("tool not exported")
            } else if !args.is_object() || args_json.len() > limit {
                Some("tool arguments must be a bounded object")
            } else {
                None
            };
            session.audit.event(
                Kind::Decision,
                Some(&Principal::Agent),
                Some(Scope::Tool),
                Some(reason.is_none()),
                json!({"operation":"mcp-stdio-call","tool":name,"arguments_bytes":args_json.len(),"arguments_sha256":sha256_hex(args_json.as_bytes())}),
                reason.unwrap_or("call admitted to the ordinary tool dispatcher"),
            )?;
            match (name, reason) {
                (Some(name), None) => {
                    let output = tools::call(session, name, args)?;
                    json!({"content":[{"type":"text","text":output.visible_content()}],"isError":!output.ok})
                }
                (_, Some(message)) => return Ok(Some(error(id, -32602, message))),
                (None, None) => bail!("missing tool admission decision"),
            }
        }
        _ => return Ok(Some(error(id, -32601, "method not found"))),
    };
    Ok(Some(json!({"jsonrpc":"2.0","id":id,"result":result})))
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
