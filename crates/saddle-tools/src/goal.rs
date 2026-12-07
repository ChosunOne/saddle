#[cfg(target_arch = "wasm32")]
use crate::guest::{arguments as parse_arguments, output_with_status, with_limits};
use saddle_limits as budgets;
use saddle_sdk::goal::State;
use serde::Deserialize;

#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool, configure_limits, goal};
#[cfg(target_arch = "wasm32")]
use serde_json::json;

pub struct Goal;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub action: Action,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub step: Option<u32>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Plan,
    Done,
    Finish,
    Blocked,
}

fn unused(action: Action, field: &str, given: bool) -> Result<(), String> {
    if !given {
        return Ok(());
    }
    Err(format!(
        "`{field}` does not belong to action {}; pass only what that action uses",
        name(action)
    ))
}

fn name(action: Action) -> &'static str {
    match action {
        Action::Plan => "plan",
        Action::Done => "done",
        Action::Finish => "finish",
        Action::Blocked => "blocked",
    }
}

impl Arguments {
    pub fn validate(&self) -> Result<(), String> {
        match self.action {
            Action::Plan => {
                unused(self.action, "step", self.step.is_some())?;
                unused(self.action, "note", !self.note.is_empty())?;
                unused(self.action, "summary", !self.summary.is_empty())?;
                unused(self.action, "reason", !self.reason.is_empty())?;
                if self.steps.is_empty() || self.steps.len() > budgets::goal_steps() {
                    return Err(format!(
                        "action plan needs between 1 and {} steps",
                        budgets::goal_steps()
                    ));
                }
                for (index, step) in self.steps.iter().enumerate() {
                    let number = index + 1;
                    let text = step.trim();
                    if text.is_empty() {
                        return Err(format!("step {number} is empty"));
                    }
                    if text.contains('\n') {
                        return Err(format!(
                            "step {number} is more than one line; split it into separate steps"
                        ));
                    }
                    if step.len() > budgets::goal_step_bytes() {
                        return Err(format!("step {number} exceeds the configured step limit"));
                    }
                }
            }
            Action::Done => {
                unused(self.action, "steps", !self.steps.is_empty())?;
                unused(self.action, "summary", !self.summary.is_empty())?;
                unused(self.action, "reason", !self.reason.is_empty())?;
                let Some(step) = self.step else {
                    return Err("action done needs the number of the step it finishes".into());
                };
                if step == 0 {
                    return Err("steps are numbered from 1".into());
                }
                if self.note.len() > budgets::goal_step_bytes() {
                    return Err("the note exceeds the configured step limit".into());
                }
                if self.note.contains('\n') {
                    return Err("the note is one line; put detail in your reply".into());
                }
            }
            Action::Finish => {
                unused(self.action, "steps", !self.steps.is_empty())?;
                unused(self.action, "step", self.step.is_some())?;
                unused(self.action, "note", !self.note.is_empty())?;
                unused(self.action, "reason", !self.reason.is_empty())?;
                if self.summary.trim().is_empty() {
                    return Err("action finish needs a summary of what was achieved".into());
                }
                if self.summary.len() > budgets::goal_objective_bytes() {
                    return Err("the summary exceeds the configured goal limit".into());
                }
            }
            Action::Blocked => {
                unused(self.action, "steps", !self.steps.is_empty())?;
                unused(self.action, "step", self.step.is_some())?;
                unused(self.action, "note", !self.note.is_empty())?;
                unused(self.action, "summary", !self.summary.is_empty())?;
                if self.reason.trim().is_empty() {
                    return Err(
                        "action blocked needs a reason: what stops any further progress".into(),
                    );
                }
                if self.reason.contains('\n') {
                    return Err("the reason is one line; put detail in your reply".into());
                }
                if self.reason.len() > budgets::goal_step_bytes() {
                    return Err("the reason exceeds the configured step limit".into());
                }
            }
        }
        Ok(())
    }
}

pub fn render(action: Action, state: &State) -> (String, bool) {
    let mut text = match action {
        Action::Plan => format!(
            "The plan is now {} step{} toward the person's goal.",
            state.steps.len(),
            if state.steps.len() == 1 { "" } else { "s" }
        ),
        Action::Done => "Step recorded as done.".to_owned(),
        Action::Finish => {
            "The objective is reported finished; the session stops continuing it. The person \
             still decides whether it is what they asked for."
                .to_owned()
        }
        Action::Blocked => {
            "The objective is reported blocked, so the session stops continuing it. Say in your \
             reply what you need from the person. If they write again the goal is open once more, \
             and you can plan a route you could not see before."
                .to_owned()
        }
    };
    text.push('\n');
    text.push_str(&goal_text(state));
    (text, true)
}

pub fn no_goal() -> (String, bool) {
    (
        "No goal is pinned to this conversation, so there is no progress to report. Only the \
         person sets one, with `/goal <text>`; say in your reply what you would need from them."
            .into(),
        false,
    )
}

pub fn goal_text(state: &State) -> String {
    let mut text = format!("Goal, as the person set it: {}", state.objective.trim());
    if state.steps.is_empty() {
        text.push_str("\nNo steps are planned yet.");
    } else {
        text.push('\n');
        for (index, step) in state.steps.iter().enumerate() {
            text.push_str(&format!(
                "  {}. [{}] {}",
                index + 1,
                if step.done { 'x' } else { ' ' },
                step.text.trim()
            ));
            let note = step.note.trim();
            if !note.is_empty() {
                text.push_str(" — ");
                text.push_str(note);
            }
            text.push('\n');
        }
    }
    let done = state.steps.iter().filter(|step| step.done).count();
    if !state.steps.is_empty() {
        text.push_str(&format!("{done} of {} steps done.", state.steps.len()));
    }
    if state.finished {
        if !state.summary.trim().is_empty() {
            text.push_str(&format!(
                "\nThe agent reported the objective finished: {}",
                state.summary.trim()
            ));
        }
    } else if let Some(reason) = state.blocked.as_ref().filter(|w| !w.trim().is_empty()) {
        text.push_str(&format!(
            "\nThe agent reported no further progress is possible: {}",
            reason.trim()
        ));
    }
    text
}

#[cfg(target_arch = "wasm32")]
impl Tool for Goal {
    fn describe() -> Definition {
        let _ = configure_limits();
        Definition {
            name: "goal".into(),
            description: "report progress on the goal the person pinned to this conversation \
                          with `/goal`. The objective is their words: you cannot set, replace or \
                          clear it, and must not narrow it to something easier. `plan` records the \
                          steps toward it, replacing an earlier plan; `done` marks one finished, \
                          with a line on what it established; `finish` says the objective is met \
                          and summarises what achieved it; `blocked` says no further progress is \
                          possible and gives the reason. While the goal is open the session keeps \
                          starting follow-up turns after yours end, with no announced last one, so \
                          only `finish` and `blocked` stop the work: never end a turn with a \
                          promise of what comes next, and if you are waiting on a decision only \
                          the person can make, call `blocked` with that as the reason rather than \
                          asking in your reply. Plan the whole objective into small steps, each \
                          finishable in a turn, and re-plan when the work changes shape. Do not \
                          restate the objective as a step of its own."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["plan", "done", "finish", "blocked"],
                        "description": "what to record: the steps toward the objective, one step finished, the objective met, or no further progress possible",
                    },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": budgets::goal_steps(),
                        "items": {"type": "string"},
                        "description": "for action plan: the steps toward the objective, in the order you will take them",
                    },
                    "step": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "for action done: the 1-based number of the step that is finished",
                    },
                    "note": {
                        "type": "string",
                        "description": "for action done: one line saying what finishing that step established; empty is allowed",
                    },
                    "summary": {
                        "type": "string",
                        "description": "for action finish: what achieved the objective, and anything the person should check",
                    },
                    "reason": {
                        "type": "string",
                        "description": "for action blocked: one line saying what stops any further progress and what you need from the person",
                    },
                },
                "required": ["action"],
                "additionalProperties": false,
            })
            .to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        output_with_status(with_limits(|| {
            let arguments: Arguments = parse_arguments(&arguments)?;
            arguments.validate()?;
            let state = match arguments.action {
                Action::Plan => goal::plan(&arguments.steps)?,
                Action::Done => goal::done(
                    arguments.step.ok_or("action done needs a step number")?,
                    &arguments.note,
                )?,
                Action::Finish => goal::finish(&arguments.summary)?,
                Action::Blocked => goal::blocked(&arguments.reason)?,
            };
            Ok(match state {
                Some(state) => render(arguments.action, &state),
                None => no_goal(),
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saddle_sdk::goal::Step;

    fn arguments(action: Action) -> Arguments {
        Arguments {
            action,
            steps: Vec::new(),
            step: None,
            note: String::new(),
            summary: String::new(),
            reason: String::new(),
        }
    }

    fn planned(steps: &[(&str, bool, &str)]) -> State {
        State {
            objective: "ship the retry-mode change".into(),
            steps: steps
                .iter()
                .map(|(text, done, note)| Step {
                    text: (*text).into(),
                    done: *done,
                    note: (*note).into(),
                })
                .collect(),
            finished: false,
            summary: String::new(),
            blocked: None,
        }
    }

    #[test]
    fn each_action_accepts_only_the_fields_it_uses() {
        let mut plan = arguments(Action::Plan);
        plan.steps = vec!["read the retry code".into()];
        assert!(plan.validate().is_ok());
        plan.step = Some(1);
        assert!(plan.validate().unwrap_err().contains("step"));
        plan.step = None;
        plan.summary = "done".into();
        assert!(plan.validate().unwrap_err().contains("summary"));

        let mut done = arguments(Action::Done);
        done.step = Some(2);
        done.note = "the flag was defaulted off".into();
        assert!(done.validate().is_ok());
        done.step = None;
        assert!(done.validate().unwrap_err().contains("number"));
        done.step = Some(0);
        assert!(done.validate().unwrap_err().contains("from 1"));
        done.step = Some(1);
        done.steps = vec!["a".into()];
        assert!(done.validate().unwrap_err().contains("steps"));

        let mut finish = arguments(Action::Finish);
        finish.summary = "the mode ships behind a flag".into();
        assert!(finish.validate().is_ok());
        finish.summary = "  ".into();
        assert!(finish.validate().unwrap_err().contains("summary"));
    }

    #[test]
    fn a_plan_needs_between_one_and_the_configured_number_of_steps() {
        let mut plan = arguments(Action::Plan);
        assert!(plan.validate().unwrap_err().contains("between 1"));
        plan.steps = vec![String::new()];
        assert!(plan.validate().unwrap_err().contains("empty"));
        plan.steps = vec!["two\nlines".into()];
        assert!(plan.validate().unwrap_err().contains("one line"));
        plan.steps = vec!["x".into(); budgets::goal_steps() + 1];
        assert!(plan.validate().unwrap_err().contains("between 1"));
        plan.steps = vec!["x".into(); budgets::goal_steps()];
        assert!(plan.validate().is_ok());
        plan.steps = vec!["s".repeat(budgets::goal_step_bytes() + 1)];
        assert!(plan.validate().unwrap_err().contains("limit"));
    }

    #[test]
    fn a_step_note_is_one_bounded_line() {
        let mut done = arguments(Action::Done);
        done.step = Some(1);
        done.note = "n".repeat(budgets::goal_step_bytes() + 1);
        assert!(done.validate().unwrap_err().contains("limit"));
        done.note = "two\nlines".into();
        assert!(done.validate().unwrap_err().contains("one line"));
    }

    #[test]
    fn the_rendered_goal_carries_the_objective_ticks_and_notes() {
        let state = planned(&[
            ("read the retry code", true, "one loop builds retries"),
            ("add the mode", false, ""),
            ("run the tests", false, ""),
        ]);
        let text = goal_text(&state);
        assert!(text.contains("Goal, as the person set it: ship the retry-mode change"));
        assert!(text.contains("  1. [x] read the retry code — one loop builds retries"));
        assert!(text.contains("  2. [ ] add the mode"));
        assert!(text.contains("1 of 3 steps done."));
        assert!(!text.contains("follow-up turn"));
        assert!(!text.contains("reported the objective finished"));
    }

    #[test]
    fn a_finished_goal_says_what_finished_it_and_never_promises_another_turn() {
        let mut state = planned(&[("one step", true, "")]);
        state.finished = true;
        state.summary = "the flag is on for everyone".into();
        let text = goal_text(&state);
        assert!(!text.contains("follow-up turn"));
        assert!(text.contains("reported the objective finished: the flag is on for everyone"));
    }

    #[test]
    fn a_blocked_goal_says_why_and_that_the_loop_has_stopped() {
        let mut state = planned(&[("one step", false, "")]);
        state.blocked = Some("the token is in the person's key store".into());
        let text = goal_text(&state);
        assert!(
            text.contains(
                "no further progress is possible: the token is in the person's key store"
            ),
            "{text}"
        );
        assert!(!text.contains("reported the objective finished"), "{text}");
        let (rendered, ok) = render(Action::Blocked, &state);
        assert!(ok);
        assert!(
            rendered.starts_with("The objective is reported blocked"),
            "{rendered}"
        );
        assert!(
            rendered.contains("the goal is open once more"),
            "{rendered}"
        );
    }

    #[test]
    fn a_blocked_action_needs_a_bounded_one_line_reason_and_nothing_else() {
        let mut blocked = arguments(Action::Blocked);
        assert!(blocked.validate().unwrap_err().contains("needs a reason"));
        blocked.reason = "  ".into();
        assert!(blocked.validate().unwrap_err().contains("needs a reason"));
        blocked.reason = "two\nlines".into();
        assert!(blocked.validate().unwrap_err().contains("one line"));
        blocked.reason = "r".repeat(budgets::goal_step_bytes() + 1);
        assert!(blocked.validate().unwrap_err().contains("limit"));
        blocked.reason = "the key store is not in my reach".into();
        assert!(blocked.validate().is_ok());
        blocked.summary = "a summary belongs to finish".into();
        assert!(blocked.validate().unwrap_err().contains("summary"));
        blocked.summary = String::new();
        blocked.steps = vec!["a step".into()];
        assert!(blocked.validate().unwrap_err().contains("steps"));
    }

    #[test]
    fn a_call_records_its_action_and_returns_the_whole_state() {
        let state = planned(&[("read the retry code", true, "")]);
        let (text, ok) = render(Action::Done, &state);
        assert!(ok);
        assert!(text.starts_with("Step recorded as done."), "{text}");
        assert!(text.contains("1. [x] read the retry code"), "{text}");
        let (text, ok) = render(Action::Plan, &state);
        assert!(ok);
        assert!(text.contains("The plan is now 1 step"), "{text}");
    }

    #[test]
    fn a_conversation_without_a_goal_says_only_the_person_can_set_one() {
        let (text, ok) = no_goal();
        assert!(!ok);
        assert!(text.contains("`/goal <text>`"), "{text}");
        assert!(text.contains("Only the person"), "{text}");
    }

    #[test]
    fn an_empty_step_list_is_what_a_goal_just_set_looks_like() {
        let state = planned(&[]);
        let text = goal_text(&state);
        assert!(text.contains("No steps are planned yet."));
        assert!(!text.contains("steps done."));
    }
}
