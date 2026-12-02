use std::collections::BTreeMap;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use saddle_cap::{Principal, Scope};
use saddle_policy::{Kind, audit::sha256_hex};
use serde_json::{Value, from_slice, json, to_writer};

use crate::provider::ToolDef;
use crate::session::Session;
use crate::tools;
use crate::tools::ToolOutput;

pub const SUPPORTED: &[&str] = &[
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
    for name in selected {
        if !SUPPORTED.contains(&name.as_str()) {
            bail!("tool {name:?} is not supported by the stdio bridge");
        }
        if !loaded.iter().any(|def| def.name == *name) {
            bail!("tool {name:?} is not enabled in this workspace");
        }
    }
    let mut protocol = Protocol::new(
        loaded
            .iter()
            .filter(|def| selected.iter().any(|name| name == def.name.as_ref())),
    );
    let limit = session.setup.tool_limits.plugin_input_bytes;
    let mut line = Vec::new();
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
        if let Some(reply) = protocol.frame(session, &line, tools::call)? {
            to_writer(&mut output, &reply)?;
            writeln!(output)?;
            output.flush()?;
        }
    }
}

pub struct Protocol {
    catalog: BTreeMap<String, Value>,
    initialized: bool,
}

impl Protocol {
    pub fn new<'a>(definitions: impl IntoIterator<Item = &'a ToolDef>) -> Self {
        Self {
            catalog: definitions.into_iter().map(|def| (
                def.name.to_string(),
                json!({"name":def.name,"description":def.description,"inputSchema":def.schema}),
            )).collect(),
            initialized: false,
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.catalog.keys().map(String::as_str)
    }

    pub fn frame(
        &mut self,
        session: &mut Session,
        line: &[u8],
        dispatch: impl FnOnce(&mut Session, &str, &Value) -> Result<ToolOutput>,
    ) -> Result<Option<Value>> {
        match from_slice::<Value>(line) {
            Ok(message) => self.handle(session, &message, dispatch),
            Err(_) => Ok(Some(error(&Value::Null, -32700, "parse error"))),
        }
    }

    fn handle(
        &mut self,
        session: &mut Session,
        message: &Value,
        dispatch: impl FnOnce(&mut Session, &str, &Value) -> Result<ToolOutput>,
    ) -> Result<Option<Value>> {
        let limit = session.setup.tool_limits.plugin_input_bytes;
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
            "initialize" if !self.initialized => {
                let Some(version) = params["protocolVersion"].as_str() else {
                    return Ok(Some(error(id, -32602, "missing protocol version")));
                };
                let version = if matches!(version, "2024-11-05" | "2025-03-26" | PROTOCOL) {
                    version
                } else {
                    PROTOCOL
                };
                self.initialized = true;
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"saddle","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            _ if !self.initialized => return Ok(Some(error(id, -32000, "server not initialized"))),
            "tools/list" => json!({"tools":self.catalog.values().collect::<Vec<_>>()}),
            "tools/call" => {
                let empty = json!({});
                let args = params.get("arguments").unwrap_or(&empty);
                let args_json = args.to_string();
                let name = params["name"]
                    .as_str()
                    .filter(|n| self.catalog.contains_key(*n));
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
                        let output = dispatch(session, name, args)?;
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
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub struct LocalBridge {
    listener: UnixListener,
    stream: Option<UnixStream>,
    connected: bool,
    input: Vec<u8>,
    protocol: Protocol,
}

impl LocalBridge {
    pub fn new(path: &Path, protocol: Protocol) -> Result<Self> {
        let listener =
            UnixListener::bind(path).context("binding the private saddle tool bridge")?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            stream: None,
            connected: false,
            input: Vec::new(),
            protocol,
        })
    }

    pub fn pump(
        &mut self,
        session: &mut Session,
        dispatch: impl FnOnce(&mut Session, &str, &Value) -> Result<ToolOutput>,
    ) -> Result<()> {
        if !self.connected {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(true)?;
                    self.stream = Some(stream);
                    self.connected = true;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        let limit = session
            .setup
            .tool_limits
            .plugin_input_bytes
            .saturating_add(session.setup.tool_limits.metadata_bytes);
        let mut chunk = [0u8; 8192];
        if !self.input.contains(&b'\n') {
            match stream.read(&mut chunk) {
                Ok(0) => {
                    self.stream = None;
                    return Ok(());
                }
                Ok(n) => self.input.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
        let end = self.input.iter().position(|b| *b == b'\n');
        if end.unwrap_or(self.input.len()) >= limit {
            bail!("mcp stdio message exceeds configured input limit");
        }
        if let Some(end) = end {
            let line: Vec<_> = self.input.drain(..=end).collect();
            if let Some(reply) = self.protocol.frame(session, &line, dispatch)? {
                stream.set_nonblocking(false)?;
                stream.set_write_timeout(Some(Duration::from_secs(1)))?;
                to_writer(&mut *stream, &reply)?;
                writeln!(stream)?;
                stream.set_nonblocking(true)?;
            }
        }
        Ok(())
    }
}

pub fn relay(path: &Path) -> Result<()> {
    let stream = UnixStream::connect(path)?;
    let mut writer = stream.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut writer);
        let _ = writer.shutdown(Shutdown::Write);
    });
    io::copy(&mut stream.try_clone()?, &mut io::stdout().lock())?;
    Ok(())
}
