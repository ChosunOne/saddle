use saddle_limits as budgets;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::configure_limits;
use std::fmt::Write as _;

use saddle_sdk::ExecReply;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Command, Definition, Output, Task, Tool, execute, start_task, wake_task};
use serde::Deserialize;
#[cfg(target_arch = "wasm32")]
use serde_json::json;

pub struct Bash;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub command: String,
    pub timeout_secs: Option<u64>,
    pub no_timeout: Option<bool>,
    pub listen: Option<String>,
    #[serde(default)]
    pub background: bool,
    pub wake: Option<bool>,
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn format_task(task: &Task) -> String {
    let status = if task.running { "running" } else { "finished" };
    let output = render(&task.output, !task.running);
    if output.is_empty() {
        format!("task {}: {status}", task.id)
    } else {
        format!("task {}: {status}\n{output}", task.id)
    }
}

#[cfg(target_arch = "wasm32")]
fn invoke_task(args: Arguments) -> Result<(String, bool), String> {
    if args.command.trim().is_empty() {
        return Err("run requires a nonempty command".into());
    }
    let unbounded = args.no_timeout.unwrap_or(false);
    if unbounded && !args.background {
        return Err("no_timeout is only valid with background: true".into());
    }
    if unbounded && args.timeout_secs.is_some() {
        return Err("no_timeout cannot be combined with timeout_secs".into());
    }
    if args.listen.is_some() && !args.background {
        return Err("listen is only valid with background: true".into());
    }
    let timeout_secs = match (unbounded, args.timeout_secs) {
        (true, _) => 0,
        (false, Some(secs)) => secs,
        (false, None) => budgets::exec_seconds() as u64,
    };
    let request = Command {
        argv: vec!["sh".into(), "-c".into(), args.command.clone()],
        timeout_secs,
        listen: args.listen.clone(),
    };
    if !args.background {
        if args.wake.is_some() {
            return Err("wake is only valid with background: true".into());
        }
        return execute(&request).map(|reply| format_reply(&reply));
    }
    let wake = args.wake.unwrap_or(true);
    let started = start_task(&request)?;
    let task = wake_task(&started.id, wake)?;
    let mut text = format_task(&task);
    if task.running {
        if let Some(name) = &args.listen {
            let _ = write!(
                text,
                "\nlistener {name} was bound by saddle before the command started; the accepted socket is descriptor 3 and $LISTEN_FDS is 1."
            );
        }
        if unbounded {
            text.push_str(NO_DEADLINE_INSTRUCTIONS);
        }
        text.push_str(if wake {
            WAKE_INSTRUCTIONS
        } else {
            "\nthe session will not be resumed when this finishes. To request a wake, call tasks with action: wait once."
        });
    }
    Ok((text, true))
}

#[cfg(target_arch = "wasm32")]
pub(crate) const NO_DEADLINE_INSTRUCTIONS: &str =
    "\nthis task has no deadline: it runs until you cancel it or the session closes.";

#[cfg(target_arch = "wasm32")]
pub(crate) const WAKE_INSTRUCTIONS: &str = "\nthe session will be resumed when this finishes. Do independent work if useful; otherwise end your turn now. Do not poll or call wait. After the completion notice, use tasks with action: status to read the result.";

pub fn format_reply(reply: &ExecReply) -> (String, bool) {
    let text = render(reply, true);
    (
        text,
        reply.code == Some(0) && !reply.timed_out && !reply.cancelled,
    )
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn state(task: &Task) -> String {
    if task.running {
        return "running".into();
    }
    match (
        task.output.code,
        task.output.timed_out,
        task.output.cancelled,
    ) {
        (_, true, _) => "timed out".into(),
        (_, _, true) => "cancelled".into(),
        (Some(code), _, _) => format!("finished (exit {code})"),
        _ => "finished (no exit status)".into(),
    }
}

pub fn render(reply: &ExecReply, finished: bool) -> String {
    let mut text = match (reply.code, reply.signal) {
        _ if reply.cancelled => "cancelled by the user\n".into(),
        _ if reply.timed_out => "command timed out\n".into(),
        (Some(code), _) => format!("exit code {code}\n"),
        (_, Some(signal)) => format!("killed by signal {signal}\n"),
        _ if finished => "exited\n".into(),
        _ => String::new(),
    };
    for (label, bytes) in [("stdout", &reply.stdout), ("stderr", &reply.stderr)] {
        if !bytes.is_empty() {
            let body = String::from_utf8_lossy(bytes);
            let mut end = body.len().min(budgets::exec_present_bytes());
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            let _ = writeln!(text, "--- {label} ---\n{}", body[..end].trim_end());
            if end < body.len() {
                let _ = writeln!(text, "({label} presentation truncated at configured limit)");
            }
        }
    }
    if reply.truncated {
        text.push_str("(capture truncated at configured per-stream limit)\n");
    }
    for why in reply.denials.iter().take(budgets::exec_report_denials()) {
        let _ = writeln!(text, "--- net ---\n{why}");
    }
    let mut end = text.len().min(budgets::presentation_bytes());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.trim_end().to_owned()
}

#[cfg(target_arch = "wasm32")]
impl Tool for Bash {
    fn describe() -> Definition {
        Definition {
            name:"bash".into(),
            description:"run sh -c through the delegated exec sandbox. Filesystem, environment and network reach come from this plugin's runtime grants and protected sandbox settings; network uses the policy proxy or falls back to none. background=true returns a session-owned task id promptly. With wake enabled (the default), do independent work or end your turn now. Do not poll or call tasks.wait: Saddle resumes you at completion. Then call tasks with action=status for the result. Do not launch dependent commands or commands that edit the same files before completion. Tasks stop on session exit/reload. A background task keeps the exec timeout unless no_timeout asks for no deadline, and timeout_secs can only lower it. A background task may also name a listen endpoint declared in the exec grant: saddle binds it and the command accepts connections on descriptor 3, so the command itself never binds a port and cannot reach the network. Capture is bounded per stream. Cancellation kills the process group.".into(),
            input_schema:json!({"type":"object","properties":{"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1},"no_timeout":{"type":"boolean","description":"with background: run until cancelled or the session closes instead of keeping the exec timeout; never combined with timeout_secs"},"listen":{"type":"string","description":"with background: the name of a listener the exec grant declares; saddle binds it and the command inherits the listening socket as descriptor 3"},"background":{"type":"boolean"},"wake":{"type":"boolean","description":"with background: whether the session resumes you when the task finishes (default true)"}},"required":["command"],"additionalProperties":false}).to_string(),
        }
    }
    fn invoke(arguments: String) -> Output {
        if let Err(text) = configure_limits() {
            return Output {
                text,
                is_error: true,
            };
        }
        let result = serde_json::from_str::<Arguments>(&arguments)
            .map_err(|error| format!("invalid arguments: {error}"))
            .and_then(invoke_task);
        match result {
            Ok((text, ok)) => Output {
                text,
                is_error: !ok,
            },
            Err(text) => Output {
                text,
                is_error: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_and_failure_semantics_are_guest_owned_and_bounded() {
        let mut reply = ExecReply {
            code: Some(0),
            signal: None,
            stdout: b"hello\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            cancelled: false,
            truncated: false,
            denials: vec![],
        };
        let (text, ok) = format_reply(&reply);
        assert!(ok && text.contains("exit code 0") && text.contains("hello"));
        let running = ExecReply {
            code: None,
            signal: None,
            truncated: false,
            ..reply.clone()
        };
        let streams = render(&running, false);
        assert!(!streams.contains("exited"), "{streams}");
        assert!(streams.contains("hello"), "{streams}");
        assert!(render(&running, true).starts_with("exited\n"));
        reply.cancelled = true;
        assert!(!format_reply(&reply).1);
        reply.stdout = "é".repeat(256000).into_bytes();
        assert!(format_reply(&reply).0.len() < 65536);
    }
}
