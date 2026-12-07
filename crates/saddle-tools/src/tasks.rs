#[cfg(target_arch = "wasm32")]
use crate::guest::{arguments as parse_arguments, output_with_status};
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool, cancel_task, inspect_task, list_tasks, wake_task};
use serde::Deserialize;
#[cfg(target_arch = "wasm32")]
use serde_json::json;

#[cfg(target_arch = "wasm32")]
use crate::bash::{WAKE_INSTRUCTIONS, format_task, state, succeeded};
#[cfg(target_arch = "wasm32")]
use std::fmt::Write as _;

pub struct Tasks;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    Status,
    List,
    Cancel,
    Wait,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub action: Action,
    pub task_id: Option<String>,
}

#[cfg(target_arch = "wasm32")]
fn invoke_arguments(arguments: &str) -> Result<(String, bool), String> {
    let args: Arguments = parse_arguments(arguments)?;
    match args.action {
        Action::List => {
            if args.task_id.is_some() {
                return Err("task_id is not valid for action list".into());
            }
            let tasks = list_tasks()?;
            let text = if tasks.is_empty() {
                "no background tasks".to_owned()
            } else {
                let mut text = String::new();
                for (index, task) in tasks.iter().enumerate() {
                    if index != 0 {
                        text.push('\n');
                    }
                    let _ = write!(text, "{}: {}", task.id, state(task));
                }
                text
            };
            Ok((text, true))
        }
        Action::Wait => {
            let id = args.task_id.ok_or("wait requires task_id")?;
            let task = wake_task(&id, true)?;
            let mut text = format_task(&task);
            if task.running {
                text.push_str("\nwake armed:");
                text.push_str(WAKE_INSTRUCTIONS);
            } else {
                text.push_str("\nit has already finished, so there is nothing to wait for; its output is above");
            }
            Ok((text, true))
        }
        Action::Status | Action::Cancel => {
            let id = args.task_id.ok_or("status/cancel requires task_id")?;
            let cancel = matches!(args.action, Action::Cancel);
            let task = if cancel {
                cancel_task(&id)?
            } else {
                inspect_task(&id)?
            };
            let ok = task.running || succeeded(&task.output) || cancel;
            let mut text = format_task(&task);
            if task.running && !cancel {
                text.push_str("\nif wake is enabled (the default):");
                text.push_str(WAKE_INSTRUCTIONS);
            }
            Ok((text, ok))
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl Tool for Tasks {
    fn describe() -> Definition {
        Definition {
            name: "tasks".into(),
            description: "manage background tasks started by bash. With wake enabled (the default), \
                          do independent work or end your turn; do not poll. Saddle resumes you at \
                          completion. Then call action=status for the exit status and bounded output. \
                          action=wait is nonblocking: use it once to enable a wake for a running task \
                          started with wake=false, then end your turn if you have no independent work. \
                          action=list shows tasks and states without output. action=cancel stops the \
                          process group and briefly waits for cleanup. Only the task's owning principal \
                          can access it; finished results remain available until evicted."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "list", "cancel", "wait"],
                        "description": "status reads the result after the completion notice; do not poll a task with wake enabled. Do independent work or end your turn and let Saddle resume you. status, cancel and wait need task_id; list does not",
                    },
                    "task_id": {
                        "type": "string",
                        "description": "the id bash returned when it started the task",
                    },
                },
                "required": ["action"],
                "additionalProperties": false,
            })
            .to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        output_with_status(invoke_arguments(&arguments))
    }
}
