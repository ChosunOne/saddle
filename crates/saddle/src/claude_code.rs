use std::path::Path;
use std::process::Child;
use std::time::Duration;

use anyhow::Result;
use anyhow::ensure;

use crate::provider::CLAUDE_CODE_EFFORTS;
#[cfg(not(unix))]
use anyhow::bail;
use serde_json::Value;

#[cfg(unix)]
use unix::{auth_status as unix_auth_status, turn as unix_turn};

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Text(String),
    Tick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStatus {
    LoggedIn,
    LoggedOut,
    UnsupportedMethod,
}

#[allow(
    clippy::too_many_arguments,
    reason = "keeps the launch, stream, and cancellation contracts explicit"
)]
pub fn turn(
    state_root: &Path,
    spawn: impl FnOnce(&[String], &Path) -> Result<Child>,
    model: &str,
    effort: Option<&str>,
    system: &str,
    prompt: &str,
    mcp_config: Option<&Value>,
    max_turns: usize,
    timeout: Duration,
    pump: impl FnMut(Event) -> Result<()>,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    if let Some(effort) = effort {
        ensure!(
            !effort.is_empty() && !effort.starts_with('-') && CLAUDE_CODE_EFFORTS.contains(&effort),
            "invalid Claude Code effort level"
        );
    }
    #[cfg(unix)]
    {
        unix_turn(
            state_root, spawn, model, effort, system, prompt, mcp_config, max_turns, timeout, pump,
            cancelled,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (
            state_root, spawn, model, effort, system, prompt, mcp_config, max_turns, timeout, pump,
            cancelled,
        );
        bail!("claude code subprocess transport is unavailable on this platform")
    }
}

pub fn auth_status(
    state_root: &Path,
    spawn: impl FnOnce(&[String], &Path) -> Result<Child>,
) -> Result<AuthStatus> {
    #[cfg(unix)]
    {
        unix_auth_status(state_root, spawn)
    }
    #[cfg(not(unix))]
    {
        let _ = (state_root, spawn);
        bail!("claude code subprocess transport is unavailable on this platform")
    }
}

#[cfg(unix)]
mod unix {
    use std::collections::BTreeMap;
    use std::fs::OpenOptions;
    use std::io::{Error, ErrorKind, Read, Write};
    use std::mem::zeroed;
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::process::{Child, ExitStatus};
    use std::thread::{Builder as ThreadBuilder, sleep};
    use std::time::{Duration, Instant};

    use anyhow::{Result, anyhow, bail, ensure};
    use libc::{
        F_GETFL, F_SETFL, O_NONBLOCK, P_PID, SIGKILL, WEXITED, WNOHANG, WNOWAIT, fcntl, kill,
        pid_t, siginfo_t, waitid,
    };
    use serde_json::{Value, from_slice, json, to_vec};
    use tempfile::{Builder as TempBuilder, TempDir};

    use crate::provider::Cancelled;

    use super::{AuthStatus, Event};

    const AUTH_DEADLINE: Duration = Duration::from_secs(5);
    const TICK: Duration = Duration::from_millis(20);
    const IO_INTERVAL: Duration = Duration::from_millis(10);
    const MAX_FRAME: usize = 1024 * 1024;
    const MAX_TURN_OUTPUT: usize = 64 * 1024 * 1024;
    const MAX_AUTH_OUTPUT: usize = 64 * 1024;
    const MCP_SERVER: &str = "saddle";
    const MCP_TOOL_PREFIX: &str = "mcp__saddle__";

    fn private_dir(state_root: &Path) -> Result<TempDir> {
        ensure!(
            state_root.is_absolute(),
            "claude code state directory must be absolute"
        );
        TempBuilder::new()
            .prefix("claude-code-")
            .tempdir_in(state_root)
            .map_err(|_| anyhow!("could not make a private Claude Code working directory"))
    }

    fn arguments() -> Vec<String> {
        [
            "--setting-sources", "",
            "--settings", r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"autoMemoryEnabled":false}"#,
        ].into_iter().map(str::to_owned).collect()
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "keeps the launch, stream, and cancellation contracts explicit"
    )]
    pub(super) fn turn(
        state_root: &Path,
        spawn: impl FnOnce(&[String], &Path) -> Result<Child>,
        model: &str,
        effort: Option<&str>,
        system: &str,
        prompt: &str,
        mcp_config: Option<&Value>,
        max_turns: usize,
        timeout: Duration,
        mut pump: impl FnMut(Event) -> Result<()>,
        cancelled: impl Fn() -> bool,
    ) -> Result<()> {
        ensure!(max_turns > 0, "claude code max-turns must be positive");
        ensure!(
            !model.is_empty() && !model.starts_with('-'),
            "invalid Claude Code model identifier"
        );
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow!("invalid Claude Code subprocess timeout"))?;
        check(deadline, &cancelled)?;
        let cwd = private_dir(state_root)?;
        let mut argv = arguments();
        argv.extend(
            [
                "-p",
                "--input-format",
                "text",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--tools",
                "",
                "--strict-mcp-config",
                "--permission-mode",
                "dontAsk",
                "--disable-slash-commands",
                "--no-chrome",
                "--no-session-persistence",
                "--model",
                model,
                "--max-turns",
                &max_turns.to_string(),
            ]
            .into_iter()
            .map(str::to_owned),
        );
        if let Some(effort) = effort {
            argv.extend(["--effort".to_owned(), effort.to_owned()]);
        }
        let system_path = cwd.path().join("system.txt");
        private_file(&system_path, system.as_bytes())?;
        file_argument(&mut argv, "--system-prompt-file", &system_path)?;
        add_mcp(&mut argv, cwd.path(), mcp_config)?;

        let mut stream = Stream {
            saddle_tools: mcp_config.is_some_and(has_saddle_tools),
            ..Stream::default()
        };
        let mut frames = Frames::default();
        let status = run(
            || spawn(&argv, cwd.path()),
            Some(prompt.as_bytes()),
            deadline,
            &cancelled,
            |output| match output {
                Output::Tick => pump(Event::Tick),
                Output::Bytes(bytes) => frames.bytes(bytes, |frame| {
                    check(deadline, &cancelled)?;
                    stream.frame(frame, &mut pump)
                }),
                Output::Eof => frames.finish(|frame| stream.frame(frame, &mut pump)),
            },
        )?;
        ensure!(
            status.success(),
            "claude code exited unsuccessfully; check the installed CLI and its login"
        );
        ensure!(
            stream.complete,
            "claude code closed the stream without a result"
        );
        Ok(())
    }

    fn private_file(path: &Path, data: &[u8]) -> Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(data))
            .map_err(|_| anyhow!("could not prepare private Claude Code input"))
    }

    fn file_argument(argv: &mut Vec<String>, flag: &str, path: &Path) -> Result<()> {
        let path = path
            .to_str()
            .ok_or_else(|| anyhow!("private Claude Code path is not UTF-8"))?;
        argv.extend([flag.to_owned(), path.to_owned()]);
        Ok(())
    }

    fn add_mcp(argv: &mut Vec<String>, cwd: &Path, config: Option<&Value>) -> Result<()> {
        let empty = json!({"mcpServers": {}});
        let config = config.unwrap_or(&empty);
        let servers = config
            .get("mcpServers")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("invalid Claude Code MCP configuration"))?;
        ensure!(
            servers.keys().all(|name| name == MCP_SERVER),
            "invalid claude code MCP server name"
        );
        let path = cwd.join("mcp.json");
        let data = to_vec(config)
            .map_err(|_| anyhow!("could not serialize Claude Code MCP configuration"))?;
        private_file(&path, &data)?;
        file_argument(argv, "--mcp-config", &path)?;
        if servers.is_empty() {
            argv.extend(["--disallowedTools".to_owned(), "mcp__*".to_owned()]);
        } else {
            argv.extend(["--allowedTools".to_owned(), format!("{MCP_TOOL_PREFIX}*")]);
        }
        Ok(())
    }

    fn has_saddle_tools(config: &Value) -> bool {
        config["mcpServers"].get(MCP_SERVER).is_some()
    }

    pub(super) fn auth_status(
        state_root: &Path,
        spawn: impl FnOnce(&[String], &Path) -> Result<Child>,
    ) -> Result<AuthStatus> {
        let deadline = Instant::now() + AUTH_DEADLINE;
        let cwd = private_dir(state_root)?;
        let mut argv = arguments();
        argv.extend(["auth".to_owned(), "status".to_owned()]);
        let mut data = Vec::new();
        let status = run(
            || spawn(&argv, cwd.path()),
            None,
            deadline,
            &|| false,
            |output| {
                if let Output::Bytes(bytes) = output {
                    ensure!(
                        data.len() + bytes.len() <= MAX_AUTH_OUTPUT,
                        "claude code authentication status exceeded its size limit"
                    );
                    data.extend_from_slice(bytes);
                }
                Ok(())
            },
        )?;
        parse_auth(status.code(), &data)
    }

    fn parse_auth(code: Option<i32>, data: &[u8]) -> Result<AuthStatus> {
        let status: Value = from_slice(data)
            .map_err(|_| anyhow!("claude code returned invalid authentication status"))?;
        match (
            code,
            status["loggedIn"].as_bool(),
            status["authMethod"].as_str(),
        ) {
            (Some(0), Some(true), Some("claude.ai")) => Ok(AuthStatus::LoggedIn),
            (Some(0), Some(true), Some(method)) if method != "none" => {
                Ok(AuthStatus::UnsupportedMethod)
            }
            (Some(1), Some(false), Some("none") | None) => Ok(AuthStatus::LoggedOut),
            _ => bail!("claude code returned inconsistent authentication status"),
        }
    }

    enum Output<'a> {
        Tick,
        Bytes(&'a [u8]),
        Eof,
    }

    fn check(deadline: Instant, cancelled: &impl Fn() -> bool) -> Result<()> {
        if cancelled() {
            return Err(Cancelled.into());
        }
        ensure!(
            Instant::now() < deadline,
            "claude code subprocess timed out"
        );
        Ok(())
    }

    fn nonblocking(fd: RawFd) -> Result<()> {
        unsafe {
            let flags = fcntl(fd, F_GETFL);
            ensure!(
                flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) >= 0,
                "could not configure Claude Code subprocess pipes"
            );
        }
        Ok(())
    }

    fn run(
        spawn: impl FnOnce() -> Result<Child>,
        input: Option<&[u8]>,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
        mut consume: impl FnMut(Output<'_>) -> Result<()>,
    ) -> Result<ExitStatus> {
        check(deadline, cancelled)?;
        let child = spawn()?;
        let mut child = Process(Some(child));
        let mut stdout = child
            .child()?
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing Claude Code output pipe"))?;
        let mut stdin = child.child()?.stdin.take();
        let mut stderr = child.child()?.stderr.take();
        ensure!(
            input.is_none() || stdin.is_some(),
            "missing Claude Code input pipe"
        );
        nonblocking(stdout.as_raw_fd())?;
        if let Some(stderr) = &stderr {
            nonblocking(stderr.as_raw_fd())?;
        }
        if let Some(stdin) = &stdin {
            nonblocking(stdin.as_raw_fd())?;
        }
        let mut input = input.unwrap_or_default();
        let mut out = [0; 16 * 1024];
        let mut size = 0;
        let mut next_tick = Instant::now();
        let mut eof = false;
        loop {
            check(deadline, cancelled)?;
            if Instant::now() >= next_tick {
                consume(Output::Tick)?;
                next_tick = Instant::now() + TICK;
            }
            let mut progressed = false;
            if input.is_empty() {
                stdin = None;
            } else if let Some(pipe) = &mut stdin {
                match pipe.write(&input[..input.len().min(out.len())]) {
                    Ok(n) => {
                        input = &input[n..];
                        progressed = n > 0;
                    }
                    Err(err) if idle(&err) => {}
                    Err(err) if err.kind() == ErrorKind::BrokenPipe => stdin = None,
                    Err(_) => bail!("could not write the Claude Code prompt"),
                }
            }
            if !eof {
                match stdout.read(&mut out) {
                    Ok(0) => {
                        eof = true;
                        consume(Output::Eof)?;
                    }
                    Ok(n) => {
                        progressed = true;
                        size += n;
                        ensure!(
                            size <= MAX_TURN_OUTPUT,
                            "claude code output exceeded its size limit"
                        );
                        consume(Output::Bytes(&out[..n]))?;
                    }
                    Err(err) if idle(&err) => {}
                    Err(_) => bail!("could not read Claude Code output"),
                }
            }
            if let Some(pipe) = &mut stderr {
                match pipe.read(&mut out) {
                    Ok(0) => stderr = None,
                    Ok(_) => progressed = true,
                    Err(err) if idle(&err) => {}
                    Err(_) => stderr = None,
                }
            }
            if eof && child.exited()? {
                let status = child.finish()?;
                ensure!(
                    !status.success() || input.is_empty(),
                    "claude code closed its prompt input early"
                );
                return Ok(status);
            }
            if !progressed {
                sleep(IO_INTERVAL);
            }
        }
    }

    fn idle(err: &Error) -> bool {
        matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
    }

    struct Process(Option<Child>);

    impl Process {
        fn child(&mut self) -> Result<&mut Child> {
            self.0
                .as_mut()
                .ok_or_else(|| anyhow!("claude code process is already reaped"))
        }

        fn exited(&mut self) -> Result<bool> {
            unsafe {
                let mut info: siginfo_t = zeroed();
                let result = waitid(
                    P_PID,
                    self.child()?.id(),
                    &mut info,
                    WEXITED | WNOHANG | WNOWAIT,
                );
                if result == 0 {
                    Ok(info.si_pid() != 0)
                } else if Error::last_os_error().kind() == ErrorKind::Interrupted {
                    Ok(false)
                } else {
                    bail!("could not observe Claude Code process status")
                }
            }
        }

        fn finish(&mut self) -> Result<ExitStatus> {
            let child = self.child()?;
            kill_group(child);
            let status = child
                .wait()
                .map_err(|_| anyhow!("could not reap Claude Code"))?;
            self.0 = None;
            Ok(status)
        }
    }

    fn kill_group(child: &Child) {
        unsafe {
            kill(-(child.id() as pid_t), SIGKILL);
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let Some(mut child) = self.0.take() else {
                return;
            };
            kill_group(&child);
            let _ = child.kill();
            for _ in 0..10 {
                match child.try_wait() {
                    Ok(None) => sleep(IO_INTERVAL),
                    _ => return,
                }
            }
            let _ = ThreadBuilder::new()
                .name("claude-code-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }

    #[derive(Default)]
    struct Frames(Vec<u8>);

    impl Frames {
        fn bytes(
            &mut self,
            mut bytes: &[u8],
            mut frame: impl FnMut(&[u8]) -> Result<()>,
        ) -> Result<()> {
            while let Some(at) = bytes.iter().position(|&byte| byte == b'\n') {
                let line = &bytes[..at];
                if self.0.is_empty() {
                    Self::check_size(line.len())?;
                    Self::emit(line, &mut frame)?;
                } else {
                    self.append(line)?;
                    self.finish(&mut frame)?;
                }
                bytes = &bytes[at + 1..];
            }
            self.append(bytes)
        }

        fn check_size(len: usize) -> Result<()> {
            ensure!(
                len <= MAX_FRAME,
                "claude code stream frame exceeded its size limit"
            );
            Ok(())
        }

        fn append(&mut self, bytes: &[u8]) -> Result<()> {
            Self::check_size(self.0.len().saturating_add(bytes.len()))?;
            self.0.extend_from_slice(bytes);
            Ok(())
        }

        fn emit(line: &[u8], mut frame: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
            if !line.iter().all(u8::is_ascii_whitespace) {
                frame(line)?;
            }
            Ok(())
        }

        fn finish(&mut self, frame: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
            Self::emit(&self.0, frame)?;
            self.0.clear();
            Ok(())
        }
    }

    #[derive(Default)]
    struct Stream {
        saddle_tools: bool,
        complete: bool,
        emitted_text: bool,
        message_id: Option<String>,
        partial_text: BTreeMap<u64, String>,
    }

    impl Stream {
        fn text(&mut self, text: &str, pump: &mut impl FnMut(Event) -> Result<()>) -> Result<()> {
            if !text.is_empty() {
                self.emitted_text = true;
                pump(Event::Text(text.to_owned()))?;
            }
            Ok(())
        }

        fn validate_tool_block(&self, block: &Value, main_thread: bool) -> Result<()> {
            match block["type"].as_str() {
                Some("tool_use") => ensure!(
                    self.saddle_tools
                        && main_thread
                        && block["name"]
                            .as_str()
                            .and_then(|name| name.strip_prefix(MCP_TOOL_PREFIX))
                            .is_some_and(|name| !name.is_empty()
                                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')),
                    "claude code attempted to use a tool outside the saddle bridge"
                ),
                Some("server_tool_use" | "mcp_tool_use") => {
                    bail!("claude code attempted to use a tool outside the saddle bridge")
                }
                _ => {}
            }
            Ok(())
        }

        fn frame(&mut self, raw: &[u8], pump: &mut impl FnMut(Event) -> Result<()>) -> Result<()> {
            let msg: Value =
                from_slice(raw).map_err(|_| anyhow!("claude code returned invalid stream JSON"))?;
            let kind = msg["type"]
                .as_str()
                .ok_or_else(|| anyhow!("claude code returned an invalid stream event"))?;
            if kind == "result" {
                ensure!(!self.complete, "claude code returned more than one result");
                match (msg["subtype"].as_str(), msg["is_error"].as_bool()) {
                    (Some("success"), Some(false)) => {}
                    (Some("error_max_turns"), _) => bail!("claude code reached its turn limit"),
                    _ => bail!(
                        "claude code reported an unsuccessful result; check its login and model availability"
                    ),
                }
                if !self.emitted_text
                    && let Some(text) = msg["result"].as_str()
                {
                    self.text(text, pump)?;
                }
                self.complete = true;
                return Ok(());
            }
            let main_thread = !self.complete && msg["parent_tool_use_id"].is_null();
            if kind == "stream_event" && msg["event"]["type"] == "content_block_start" {
                self.validate_tool_block(&msg["event"]["content_block"], main_thread)?;
            } else if kind == "assistant"
                && let Some(blocks) = msg["message"]["content"].as_array()
            {
                for block in blocks {
                    self.validate_tool_block(block, main_thread)?;
                }
            }
            if !main_thread {
                return Ok(());
            }
            match kind {
                "stream_event" => {
                    let event = &msg["event"];
                    let text = match event["type"].as_str() {
                        Some("message_start") => {
                            self.message_id = event["message"]["id"].as_str().map(str::to_owned);
                            self.partial_text.clear();
                            None
                        }
                        Some("content_block_start") if event["content_block"]["type"] == "text" => {
                            event["content_block"]["text"].as_str()
                        }
                        Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                            event["delta"]["text"].as_str()
                        }
                        _ => None,
                    };
                    if let (Some(text), Some(index)) = (text, event["index"].as_u64())
                        && !text.is_empty()
                    {
                        self.partial_text.entry(index).or_default().push_str(text);
                        self.text(text, pump)?;
                    }
                }
                "assistant" => {
                    let message = &msg["message"];
                    ensure!(
                        msg["error"].is_null() && message["error"].is_null(),
                        "claude code reported an assistant error; check its login and model availability"
                    );
                    if let Some(blocks) = message["content"].as_array() {
                        for block in blocks.iter().filter(|block| block["type"] == "text") {
                            if let Some(text) = block["text"].as_str() {
                                let partial =
                                    if self.message_id.as_deref() == message["id"].as_str() {
                                        self.partial_text
                                            .iter()
                                            .find(|(_, s)| text.starts_with(s.as_str()))
                                            .map(|(&i, _)| i)
                                    } else {
                                        None
                                    };
                                let streamed = partial
                                    .and_then(|i| self.partial_text.remove(&i))
                                    .unwrap_or_default();
                                self.text(&text[streamed.len()..], pump)?;
                            }
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::fs::{read_dir, read_to_string};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        use anyhow::Result;
        use serde_json::json;
        use tempfile::tempdir;

        use super::{AuthStatus, Event, Frames, MAX_FRAME, Stream, parse_auth, turn};

        #[test]
        fn fake_stream_emits_only_main_text_and_deduplicates_assistant() -> Result<()> {
            let mut stream = Stream::default();
            let mut frames = Frames::default();
            let mut seen = Vec::new();
            let mut pump = |event| {
                seen.push(event);
                Ok(())
            };
            let mut frame = |line: &[u8]| stream.frame(line, &mut pump);
            let fake = concat!(
                "\r\n",
                r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}"#,
                "\n",
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hé"}}}"#,
                "\n",
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"llo"}}}"#,
                "\n",
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"hidden"}}}"#,
                "\n",
                r#"{"type":"assistant","parent_tool_use_id":"tool1","message":{"content":[{"type":"text","text":"nested"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Héllo"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":" world"}]}}"#,
                "\n",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"duplicate"}"#,
            );
            for part in fake.as_bytes().chunks(7) {
                frames.bytes(part, &mut frame)?;
            }
            frames.finish(&mut frame)?;
            assert!(stream.complete);
            assert_eq!(
                seen,
                [
                    Event::Text("Hé".into()),
                    Event::Text("llo".into()),
                    Event::Text(" world".into())
                ]
            );
            Ok(())
        }

        #[test]
        fn frame_output_does_not_depend_on_read_boundaries() -> Result<()> {
            let data = "\r\n \t\nα\r\nhello\n\n\t世界".as_bytes();
            let expected = data
                .split(|&b| b == b'\n')
                .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
                .collect::<Vec<_>>();
            for first in 0..=data.len() {
                for second in first..=data.len() {
                    let mut frames = Frames::default();
                    let mut seen = Vec::new();
                    let mut save = |line: &[u8]| {
                        seen.push(line.to_vec());
                        Ok(())
                    };
                    frames.bytes(&data[..first], &mut save)?;
                    frames.bytes(&data[first..second], &mut save)?;
                    frames.bytes(&data[second..], &mut save)?;
                    frames.finish(&mut save)?;
                    assert_eq!(seen, expected, "splits at {first}, {second}");
                }
            }
            Ok(())
        }

        #[test]
        fn complete_frames_borrow_the_read_buffer_and_keep_the_same_limit() -> Result<()> {
            let mut frames = Frames::default();
            let mut data = vec![b'a'; MAX_FRAME];
            data.push(b'\n');
            frames.bytes(&data, |line| {
                assert_eq!(line.len(), MAX_FRAME);
                assert_eq!(line.as_ptr(), data.as_ptr());
                Ok(())
            })?;
            assert_eq!(frames.0.capacity(), 0);
            data.insert(0, b'a');
            assert!(
                frames
                    .bytes(&data, |_| panic!("oversize frame emitted"))
                    .is_err()
            );
            frames.bytes(&data[..1], |_| panic!("partial frame emitted"))?;
            assert!(
                frames
                    .bytes(&data[1..], |_| panic!("oversize split frame emitted"))
                    .is_err()
            );
            Ok(())
        }

        #[test]
        fn malformed_or_failed_frames_never_echo_payload() {
            let mut stream = Stream::default();
            let mut no_text = |_| panic!("unexpected text");
            for raw in [
                &b"unstructured sensitive-payload"[..],
                br#"{"type":"assistant","error":"invalid","message":{"content":[{"type":"text","text":"sensitive-payload"}]}}"#,
                br#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"sensitive-payload"}"#,
            ] {
                let error = stream.frame(raw, &mut no_text).unwrap_err();
                assert!(!format!("{error:#}").contains("sensitive-payload"));
            }
            let mut frames = Frames::default();
            assert!(
                frames
                    .bytes(&vec![b'a'; MAX_FRAME + 1], |_| Ok(()))
                    .is_err()
            );
        }

        #[test]
        fn rejects_tool_calls_outside_the_enabled_saddle_bridge() -> Result<()> {
            let mut stream = Stream {
                saddle_tools: true,
                ..Stream::default()
            };
            let mut no_text = |_| panic!("unexpected text");
            let allowed = br#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__saddle__read"}]}}"#;
            stream.frame(allowed, &mut no_text)?;
            for rejected in [
                &br#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Bash"}}}"#[..],
                br#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__external__read"}]}}"#,
                br#"{"type":"assistant","message":{"content":[{"type":"server_tool_use","name":"web_search"}]}}"#,
                br#"{"type":"assistant","parent_tool_use_id":"nested","message":{"content":[{"type":"tool_use","name":"mcp__saddle__read"}]}}"#,
            ] {
                assert!(stream.frame(rejected, &mut no_text).is_err());
            }
            assert!(Stream::default().frame(allowed, &mut no_text).is_err());
            Ok(())
        }

        #[test]
        fn auth_reports_only_sanitized_status() -> Result<()> {
            assert_eq!(
                parse_auth(
                    Some(0),
                    br#"{"loggedIn":true,"authMethod":"claude.ai","email":"private"}"#
                )?,
                AuthStatus::LoggedIn
            );
            assert_eq!(
                parse_auth(Some(1), br#"{"loggedIn":false,"authMethod":"none"}"#)?,
                AuthStatus::LoggedOut
            );
            assert_eq!(
                parse_auth(Some(0), br#"{"loggedIn":true,"authMethod":"api_key"}"#)?,
                AuthStatus::UnsupportedMethod
            );
            assert!(
                !format!("{:#}", parse_auth(Some(4), b"private").unwrap_err()).contains("private")
            );
            Ok(())
        }

        #[test]
        fn fake_child_reads_prompt_on_stdin_and_emits_result() -> Result<()> {
            let host = tempdir()?;
            let mut seen = Vec::new();
            turn(
                host.path(),
                |args, cwd| {
                    assert!(cwd.starts_with(host.path()));
                    assert!(args.windows(2).any(|arg| arg == ["--tools", ""]));
                    assert!(args.windows(2).any(|arg| arg == ["--effort", "high"]));
                    assert!(
                        args.windows(2)
                            .any(|arg| arg == ["--allowedTools", "mcp__saddle__*"])
                    );
                    assert!(!args.iter().any(
                        |arg| arg.contains("prompt payload") || arg.contains("system payload")
                    ));
                    assert_eq!(read_to_string(cwd.join("system.txt"))?, "system payload");
                    Ok(Command::new("/bin/sh")
                        .args(["-c", r#"
                            test "$(cat)" = 'prompt payload' || exit 7
                            printf 'discard this stderr' >&2
                            printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"reply"}'
                        "#])
                        .env_clear().env("PATH", "/usr/bin:/bin").current_dir(cwd)
                        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                        .process_group(0).spawn()?)
                },
                "sonnet",
                Some("high"),
                "system payload",
                "prompt payload",
                Some(
                    &json!({"mcpServers":{"saddle":{"type":"http","url":"http://127.0.0.1:1/mcp"}}}),
                ),
                2,
                Duration::from_secs(2),
                |event| {
                    seen.push(event);
                    Ok(())
                },
                || false,
            )?;
            assert_eq!(seen.first(), Some(&Event::Tick));
            assert!(seen.contains(&Event::Text("reply".into())));
            assert!(read_dir(host.path())?.next().is_none());
            Ok(())
        }
    }
}
