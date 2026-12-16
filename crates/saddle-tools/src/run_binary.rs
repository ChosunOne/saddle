use crate::bash::{NO_DEADLINE_INSTRUCTIONS, WAKE_INSTRUCTIONS, format_reply, render};
use crate::guest::{arguments as parse_arguments, output_with_status, with_limits};
use saddle_limits as budgets;
use saddle_sdk::{
    Definition, ExecReply, Launch, Output, Tool, run_binary_with_options, start_run_binary,
};
use serde::Deserialize;
use serde_json::json;

pub struct RunBinary;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    profile: String,
    argv: Vec<String>,
    timeout_secs: Option<u64>,
    no_timeout: Option<bool>,
    #[serde(default)]
    background: bool,
    wake: Option<bool>,
    allow_children: Option<bool>,
}

impl Tool for RunBinary {
    fn describe() -> Definition {
        Definition {
            name: "run_binary".into(),
            description: "run a program through a named launch profile (protected config fixing the executable and sandboxed or host execution). Sandboxed profiles fix helper, filesystem, and network reach (`ssh-hosts` for SSH remotes, `unix-sockets` for proxied Unix streams). Host profiles grant normal OS access and do not support `allow_children: false`. `argv` is the literal arguments without the executable. Pass `background: true` for a session-owned background task managed by `tasks` (stopped on reload/exit) and optional `no_timeout: true` (bounded by `task-max-seconds`) or `wake`. Profiles and descriptions are in the session grants.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "profile": {"type": "string"},
                    "argv": {"type": "array", "items": {"type": "string"}},
                    "timeout_secs": {"type": "integer", "minimum": 1},
                    "no_timeout": {"type": "boolean", "description": "with background: run until cancelled or the session closes instead of keeping the profile timeout; never combined with timeout_secs"},
                    "background": {"type": "boolean", "description": "start as a session-owned background task managed with the tasks tool"},
                    "wake": {"type": "boolean", "description": "with background: whether the session resumes you when the task finishes (default true)"},
                    "allow_children": {"type": "boolean", "default": true}
                },
                "required": ["profile", "argv"],
                "additionalProperties": false
            }).to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        output_with_status(with_limits(|| {
            let args: Arguments = parse_arguments(&arguments)?;
            let unbounded = args.no_timeout.unwrap_or(false);
            if unbounded && !args.background {
                return Err("no_timeout is only valid with background: true".into());
            }
            if unbounded && args.timeout_secs.is_some() {
                return Err("no_timeout cannot be combined with timeout_secs".into());
            }
            if !args.background && args.wake.is_some() {
                return Err("wake is only valid with background: true".into());
            }
            let allow_children = args.allow_children.unwrap_or(true);
            if !args.background {
                return run_binary_with_options(
                    &Launch {
                        profile: args.profile,
                        argv: args.argv,
                        timeout_secs: args.timeout_secs.unwrap_or(budgets::exec_seconds() as u64),
                    },
                    allow_children,
                )
                .map(|reply| {
                    format_reply(&ExecReply {
                        code: reply.code,
                        signal: reply.signal,
                        stdout: reply.stdout,
                        stderr: reply.stderr,
                        timed_out: reply.timed_out,
                        cancelled: reply.cancelled,
                        truncated: reply.truncated,
                        denials: reply.denials,
                    })
                });
            }
            let wake = args.wake.unwrap_or(true);
            let timeout_secs = match (unbounded, args.timeout_secs) {
                (true, _) => 0,
                (false, Some(secs)) => secs,
                (false, None) => u64::MAX,
            };
            let task = start_run_binary(
                &Launch {
                    profile: args.profile,
                    argv: args.argv,
                    timeout_secs,
                },
                allow_children,
                wake,
            )?;
            let reply = ExecReply {
                code: task.output.code,
                signal: task.output.signal,
                stdout: task.output.stdout,
                stderr: task.output.stderr,
                timed_out: task.output.timed_out,
                cancelled: task.output.cancelled,
                truncated: task.output.truncated,
                denials: task.output.denials,
            };
            let status = if task.running { "running" } else { "finished" };
            let output = render(&reply, !task.running);
            let mut text = if output.is_empty() {
                format!("task {}: {status}", task.id)
            } else {
                format!("task {}: {status}\n{output}", task.id)
            };
            if task.running {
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
        }))
    }
}
