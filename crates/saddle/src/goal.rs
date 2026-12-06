use crate::config::GoalConfig;
use crate::session::Session;
use anyhow::Result;
use saddle_cap::{Principal, Scope};
use saddle_limits as budgets;
use saddle_loader::GoalUpdate;
use saddle_policy::Kind;
use saddle_policy::Request;
use saddle_policy::audit::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::mem::take;

pub use saddle_wit::saddle::host::goal::{State, Step};

pub const DEFAULT_FOLLOW_UPS: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalStep {
    pub text: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub objective: String,
    #[serde(default)]
    pub steps: Vec<GoalStep>,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub follow_ups: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub follow_ups: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            follow_ups: DEFAULT_FOLLOW_UPS,
        }
    }
}

impl Settings {
    pub fn from_config(config: &GoalConfig) -> Self {
        Self {
            enabled: config.enabled.unwrap_or(true),
            follow_ups: config.follow_ups.unwrap_or(DEFAULT_FOLLOW_UPS),
        }
    }
}

impl Goal {
    pub fn new(objective: &str) -> Self {
        Self {
            objective: objective.trim().to_owned(),
            steps: Vec::new(),
            finished: false,
            summary: String::new(),
            follow_ups: 0,
        }
    }

    pub fn open(&self) -> bool {
        !self.finished
    }

    pub fn done(&self) -> usize {
        self.steps.iter().filter(|step| step.done).count()
    }

    pub fn state(&self) -> State {
        State {
            objective: self.objective.clone(),
            steps: self
                .steps
                .iter()
                .map(|step| Step {
                    text: step.text.clone(),
                    done: step.done,
                    note: step.note.clone(),
                })
                .collect(),
            finished: self.finished,
            summary: self.summary.clone(),
        }
    }

    pub fn apply(&mut self, update: &GoalUpdate) -> Result<(), String> {
        if self.finished {
            return Err(
                "the objective is already reported finished; only the person can set another goal"
                    .into(),
            );
        }
        match update {
            GoalUpdate::Plan(steps) => self.replan(steps),
            GoalUpdate::Done { step, note } => self.complete(*step, note),
            GoalUpdate::Finish(summary) => {
                self.finished = true;
                self.summary = summary.trim().to_owned();
                Ok(())
            }
        }
    }

    fn replan(&mut self, steps: &[String]) -> Result<(), String> {
        let previous = take(&mut self.steps);
        let mut claimed = vec![false; previous.len()];
        let mut next = Vec::with_capacity(steps.len());
        for step in steps {
            let text = step.trim().to_owned();
            let carried = previous
                .iter()
                .enumerate()
                .position(|(index, held)| !claimed[index] && held.text == text);
            next.push(match carried {
                Some(index) => {
                    claimed[index] = true;
                    GoalStep {
                        text,
                        done: previous[index].done,
                        note: previous[index].note.clone(),
                    }
                }
                None => GoalStep {
                    text,
                    done: false,
                    note: String::new(),
                },
            });
        }
        self.steps = next;
        Ok(())
    }

    fn complete(&mut self, step: u32, note: &str) -> Result<(), String> {
        let index = usize::try_from(step)
            .ok()
            .and_then(|step| step.checked_sub(1))
            .filter(|index| *index < self.steps.len())
            .ok_or_else(|| {
                format!(
                    "this goal has {} step{}, so there is no step {step}",
                    self.steps.len(),
                    if self.steps.len() == 1 { "" } else { "s" }
                )
            })?;
        let held = &mut self.steps[index];
        held.done = true;
        let note = note.trim();
        if !note.is_empty() {
            held.note = note.to_owned();
        }
        Ok(())
    }

    pub fn note(&self) -> String {
        let mut text = format!(
            "[saddle goal] This turn continues the person's open goal after the previous one ended \
             (follow-up {}). Continue from where you stopped, and do not restate the objective: \
             their words are in the system prompt.",
            self.follow_ups
        );
        if self.steps.is_empty() {
            text.push_str(" No steps are planned yet: call `goal` with action plan first.");
        } else {
            let left = self.steps.len() - self.done();
            text.push_str(&format!(
                " {left} step{} left. If nothing that you can do remains, say what blocks you in \
                 your reply and the loop stops.",
                if left == 1 { "" } else { "s" }
            ));
        }
        text
    }
}

pub fn describe(goal: &Goal, settings: &Settings) -> String {
    let mut s = String::new();
    if goal.finished {
        s.push_str(&format!(
            "GOAL (reported finished): {}\n",
            goal.objective.trim()
        ));
    } else {
        s.push_str(&format!("GOAL: {}\n", goal.objective.trim()));
    }
    if goal.steps.is_empty() {
        s.push_str("No steps are planned yet.\n");
    }
    for (index, step) in goal.steps.iter().enumerate() {
        s.push_str(&format!(
            "  {}. [{}] {}",
            index + 1,
            if step.done { 'x' } else { ' ' },
            step.text
        ));
        if !step.note.is_empty() {
            s.push_str(" — ");
            s.push_str(&step.note);
        }
        s.push('\n');
    }
    if !goal.steps.is_empty() {
        s.push_str(&format!(
            "{} of {} steps done.\n",
            goal.done(),
            goal.steps.len()
        ));
    }
    if goal.finished {
        if !goal.summary.is_empty() {
            s.push_str(&format!("What finished it: {}\n", goal.summary));
        }
    } else if settings.enabled && settings.follow_ups > 0 {
        s.push_str(&format!(
            "{} follow-up turn{} left while the goal is open.\n",
            settings.follow_ups.saturating_sub(goal.follow_ups),
            if settings.follow_ups.saturating_sub(goal.follow_ups) == 1 {
                ""
            } else {
                "s"
            }
        ));
    } else {
        s.push_str("This session does not continue the goal on its own.\n");
    }
    s
}

pub fn section(goal: &Goal, settings: &Settings) -> String {
    let mut s = String::from(
        "\nThe person pinned a goal to this conversation with `/goal` (D232). It is their words, \
         not a restatement of them: only they can replace or clear it, so work toward it as \
         written and do not quietly narrow it to something easier. Report progress with the `goal` \
         tool — plan the steps, mark one done with what it established, and finish when the \
         objective is met.\n\n",
    );
    s.push_str(&describe(goal, settings));
    if goal.finished {
        s.push_str(
            "You reported this objective finished. It no longer gets follow-up turns, and the \
             person still decides whether it is what they asked for.\n",
        );
    } else if settings.enabled && settings.follow_ups > 0 {
        s.push_str(
            "While it is open the session continues with a follow-up turn after one of yours ends \
             having done work. A turn that calls no tool is not continued, so end with the work \
             committed or a question rather than a promise of what comes next.\n",
        );
    }
    s
}

fn details(update: &GoalUpdate) -> serde_json::Value {
    match update {
        GoalUpdate::Plan(steps) => json!({
            "operation": "goal-plan",
            "steps": steps.len(),
            "steps_sha256": sha256_hex(steps.join("\u{1f}").as_bytes()),
        }),
        GoalUpdate::Done { step, note } => json!({
            "operation": "goal-done",
            "step": step,
            "note_bytes": note.len(),
            "note_sha256": sha256_hex(note.as_bytes()),
        }),
        GoalUpdate::Finish(summary) => json!({
            "operation": "goal-finish",
            "summary_bytes": summary.len(),
            "summary_sha256": sha256_hex(summary.as_bytes()),
        }),
    }
}

pub fn service(
    session: &mut Session,
    who: &Principal,
    call: &str,
    update: GoalUpdate,
) -> Result<Result<Option<State>, String>> {
    let request = Request::Plain(Scope::Tool);
    let decision = session.engine.decide(who, &request);
    session
        .audit
        .decision_for_call_details(who, &request, &decision, call, details(&update))?;
    if !decision.allow {
        return Ok(Err(format!("denied: {}", decision.explanation)));
    }
    let updated = {
        let Some(goal) = session.goal.as_mut() else {
            return Ok(Ok(None));
        };
        if let Err(why) = goal.apply(&update) {
            return Ok(Err(why));
        }
        goal.clone()
    };
    session.audit.event(
        Kind::Decision,
        Some(who),
        Some(Scope::Tool),
        Some(true),
        json!({
            "call_id": call,
            "operation": "goal-progress",
            "steps": updated.steps.len(),
            "done": updated.done(),
            "finished": updated.finished,
        }),
        "the agent reported progress on the person's goal",
    )?;
    let state = updated.state();
    session.goal = Some(updated.clone());
    if let Err(error) = save(session, Some(&updated)) {
        return Ok(Err(format!(
            "the goal changed in this conversation but could not be saved: {error:#}"
        )));
    }
    Ok(Ok(Some(state)))
}

pub fn renew(session: &mut Session) -> Result<()> {
    let Some(mut renewed) = session
        .goal
        .clone()
        .filter(|goal| goal.open() && goal.follow_ups > 0)
    else {
        return Ok(());
    };
    renewed.follow_ups = 0;
    save(session, Some(&renewed))?;
    session.goal = Some(renewed);
    Ok(())
}

pub fn save(session: &mut Session, goal: Option<&Goal>) -> Result<()> {
    let Some(conversation) = session.conversation.clone() else {
        return Ok(());
    };
    session.transcript_store()?.save_goal(&conversation, goal)
}

pub fn person(session: &mut Session, settings: &Settings, arg: &str) -> Result<String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Ok(match &session.goal {
            Some(goal) => describe(goal, settings).trim_end().to_owned(),
            None => "no goal is pinned to this conversation; `/goal <text>` sets one".to_owned(),
        });
    }
    if arg.eq_ignore_ascii_case("clear") {
        if session.goal.take().is_none() {
            return Ok("no goal was pinned to this conversation".to_owned());
        }
        session.audit.event(
            Kind::Decision,
            None,
            None,
            Some(true),
            json!({ "operation": "goal-clear" }),
            "the person cleared the goal",
        )?;
        save(session, None)?;
        return Ok(
            "goal cleared; the session stops continuing it, and the model is told on its next \
             request"
                .to_owned(),
        );
    }
    if arg.len() > budgets::goal_objective_bytes() {
        return Ok(format!(
            "the goal is longer than the configured limit of {} bytes; it was not changed",
            budgets::goal_objective_bytes()
        ));
    }
    let goal = Goal::new(arg);
    session.audit.event(
        Kind::Decision,
        None,
        None,
        Some(true),
        json!({
            "operation": "goal-set",
            "objective_bytes": goal.objective.len(),
            "objective_sha256": sha256_hex(goal.objective.as_bytes()),
        }),
        "the person pinned the goal",
    )?;
    save(session, Some(&goal))?;
    session.goal = Some(goal);
    Ok(format!(
        "goal pinned for this conversation; the model is told on its next request. While it is \
         open the session continues with a follow-up turn after one of the agent's ends having \
         done work, up to {} {}. `/goal` shows it, `/goal clear` stops it.",
        settings.follow_ups,
        if settings.follow_ups == 1 {
            "turn"
        } else {
            "turns"
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Overrides;
    use saddle_cap::PluginId;
    use std::env;
    use std::fs;

    fn goal(steps: &[(&str, bool, &str)]) -> Goal {
        Goal {
            objective: "ship the retry-mode change".into(),
            steps: steps
                .iter()
                .map(|(text, done, note)| GoalStep {
                    text: (*text).into(),
                    done: *done,
                    note: (*note).into(),
                })
                .collect(),
            finished: false,
            summary: String::new(),
            follow_ups: 0,
        }
    }

    #[test]
    fn planning_keeps_the_completion_of_a_step_whose_text_is_unchanged() {
        let mut g = goal(&[
            ("read the retry code", true, "one loop builds retries"),
            ("add the mode", false, ""),
        ]);
        g.apply(&GoalUpdate::Plan(vec![
            "read the retry code".into(),
            "add the mode".into(),
            "run the tests".into(),
        ]))
        .unwrap();
        assert_eq!(g.steps.len(), 3);
        assert!(g.steps[0].done);
        assert_eq!(g.steps[0].note, "one loop builds retries");
        assert!(!g.steps[1].done);
        assert!(!g.steps[2].done);
        g.apply(&GoalUpdate::Plan(vec!["add the mode".into()]))
            .unwrap();
        assert_eq!(g.steps.len(), 1, "a dropped step is dropped");
        assert!(!g.steps[0].done);
    }

    #[test]
    fn a_step_is_finished_by_its_number_and_a_note_stays_until_replaced() {
        let mut g = goal(&[("one", false, ""), ("two", false, "")]);
        g.apply(&GoalUpdate::Done {
            step: 2,
            note: "it was the flag".into(),
        })
        .unwrap();
        assert!(g.steps[1].done);
        assert_eq!(g.steps[1].note, "it was the flag");
        g.apply(&GoalUpdate::Done {
            step: 2,
            note: String::new(),
        })
        .unwrap();
        assert_eq!(g.steps[1].note, "it was the flag");
        let why = g
            .apply(&GoalUpdate::Done {
                step: 3,
                note: String::new(),
            })
            .unwrap_err();
        assert!(why.contains("no step 3"), "{why}");
        assert!(
            g.apply(&GoalUpdate::Done {
                step: 0,
                note: String::new()
            })
            .is_err()
        );
    }

    #[test]
    fn finishing_closes_the_goal_to_further_progress() {
        let mut g = goal(&[("one", false, "")]);
        g.apply(&GoalUpdate::Finish("the flag ships off".into()))
            .unwrap();
        assert!(g.finished);
        assert_eq!(g.summary, "the flag ships off");
        let why = g
            .apply(&GoalUpdate::Plan(vec!["something else".into()]))
            .unwrap_err();
        assert!(why.contains("already reported finished"), "{why}");
    }

    #[test]
    fn the_prompt_section_carries_the_objective_ticks_and_the_follow_up_rule() {
        let mut g = goal(&[
            ("read the retry code", true, "one loop"),
            ("add", false, ""),
        ]);
        g.follow_ups = 2;
        let text = section(&g, &Settings::default());
        assert!(text.contains("GOAL: ship the retry-mode change"), "{text}");
        assert!(
            text.contains("  1. [x] read the retry code — one loop"),
            "{text}"
        );
        assert!(text.contains("  2. [ ] add"), "{text}");
        assert!(text.contains("1 of 2 steps done."), "{text}");
        assert!(text.contains("6 follow-up turns left"), "{text}");
        assert!(!text.contains("reported finished"), "{text}");
    }

    #[test]
    fn a_finished_goal_says_that_it_gets_no_more_turns() {
        let mut g = goal(&[("one", true, "")]);
        g.finished = true;
        g.summary = "it ships behind a flag".into();
        let text = section(&g, &Settings::default());
        assert!(text.contains("GOAL (reported finished)"), "{text}");
        assert!(
            text.contains("What finished it: it ships behind a flag"),
            "{text}"
        );
        assert!(text.contains("no longer gets follow-up turns"), "{text}");
    }

    #[test]
    fn a_session_without_continuation_says_so_instead_of_promising_turns() {
        let g = goal(&[]);
        let settings = Settings {
            enabled: false,
            follow_ups: 8,
        };
        let text = section(&g, &settings);
        assert!(
            text.contains("does not continue the goal on its own"),
            "{text}"
        );
        assert!(text.contains("No steps are planned yet."), "{text}");
    }

    #[test]
    fn the_continuation_note_says_which_follow_up_it_is_and_what_is_left() {
        let mut g = goal(&[("one", true, ""), ("two", false, ""), ("three", false, "")]);
        g.follow_ups = 3;
        let note = g.note();
        assert!(note.starts_with("[saddle goal]"), "{note}");
        assert!(note.contains("follow-up 3"), "{note}");
        assert!(note.contains("2 steps left"), "{note}");
        assert!(note.contains("do not restate the objective"), "{note}");
        let empty = goal(&[]).note();
        assert!(empty.contains("action plan first"), "{empty}");
    }

    fn session() -> (tempfile::TempDir, tempfile::TempDir, Session) {
        let ws = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        let config = xdg.path().join("config");
        fs::create_dir_all(config.join("saddle")).unwrap();
        fs::write(
            config.join("saddle/config.toml"),
            "[standard-tools]\ngoal = []\n",
        )
        .unwrap();
        unsafe {
            env::set_var("XDG_CONFIG_HOME", &config);
            env::set_var("XDG_STATE_HOME", xdg.path().join("state"));
            env::set_var("HOME", xdg.path().join("home"));
        }
        let session = Session::open_with(ws.path(), None, &Overrides::default()).unwrap();
        (ws, xdg, session)
    }

    #[test]
    fn the_person_sets_shows_and_clears_the_goal_and_the_model_cannot_reach_those() {
        let (_ws, _xdg, mut session) = session();
        let settings = Settings::default();
        let set = person(&mut session, &settings, "get the login test green").unwrap();
        assert!(set.contains("goal pinned"), "{set}");
        assert_eq!(
            session.goal.as_ref().map(|g| g.objective.as_str()),
            Some("get the login test green")
        );
        let shown = person(&mut session, &settings, "  ").unwrap();
        assert!(shown.contains("GOAL: get the login test green"), "{shown}");
        let cleared = person(&mut session, &settings, "CLEAR").unwrap();
        assert!(cleared.contains("goal cleared"), "{cleared}");
        assert!(session.goal.is_none());
        assert!(
            person(&mut session, &settings, "")
                .unwrap()
                .contains("no goal")
        );
        session.close().unwrap();
    }

    #[test]
    fn a_goal_set_by_the_person_is_written_on_the_conversation_branch() {
        let (_ws, _xdg, mut session) = session();
        let id = {
            let store = session.transcript_store().unwrap();
            store.begin("p", "m").unwrap()
        };
        session.conversation = Some(id.clone());
        person(&mut session, &Settings::default(), "keep the build green").unwrap();
        let loaded = {
            let store = session.transcript_store().unwrap();
            store.load(&id).unwrap().goal
        };
        assert_eq!(
            loaded.map(|goal| goal.objective),
            Some("keep the build green".to_owned())
        );
        person(&mut session, &Settings::default(), "clear").unwrap();
        let cleared = {
            let store = session.transcript_store().unwrap();
            store.load(&id).unwrap().goal
        };
        assert!(cleared.is_none(), "clearing is recorded on the branch too");
        session.close().unwrap();
    }

    #[test]
    fn a_persons_message_renews_the_follow_up_allowance() {
        let (_ws, _xdg, mut session) = session();
        session.goal = Some(Goal {
            follow_ups: 5,
            ..Goal::new("keep the build green")
        });
        renew(&mut session).unwrap();
        assert_eq!(session.goal.as_ref().unwrap().follow_ups, 0);
        session.goal.as_mut().unwrap().finished = true;
        renew(&mut session).unwrap();
        assert_eq!(
            session.goal.as_ref().unwrap().follow_ups,
            0,
            "a finished goal is not renewed because it is not continued"
        );
        session.close().unwrap();
    }

    #[test]
    fn a_goal_longer_than_the_budget_is_refused_without_changing_the_one_in_force() {
        let (_ws, _xdg, mut session) = session();
        let settings = Settings::default();
        person(&mut session, &settings, "the first goal").unwrap();
        let long = "g".repeat(budgets::goal_objective_bytes() + 1);
        let reply = person(&mut session, &settings, &long).unwrap();
        assert!(reply.contains("not changed"), "{reply}");
        assert_eq!(
            session.goal.as_ref().map(|g| g.objective.as_str()),
            Some("the first goal")
        );
        session.close().unwrap();
    }

    #[test]
    fn a_progress_call_reports_the_state_and_is_audited_without_the_persons_words() {
        let (_ws, _xdg, mut session) = session();
        let settings = Settings::default();
        person(&mut session, &settings, "drain the migration list").unwrap();
        let who = Principal::Plugin(PluginId::new("standard-goal").unwrap());
        let update = GoalUpdate::Plan(vec!["count them".into(), "convert them".into()]);
        let state = service(&mut session, &who, "call-1", update)
            .unwrap()
            .unwrap()
            .expect("a goal is pinned");
        assert_eq!(state.steps.len(), 2);
        assert_eq!(state.objective, "drain the migration list");
        let done = service(
            &mut session,
            &who,
            "call-2",
            GoalUpdate::Done {
                step: 1,
                note: "there are 9".into(),
            },
        )
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(done.steps[0].done);
        assert!(
            service(
                &mut session,
                &who,
                "call-3",
                GoalUpdate::Finish("all converted".into())
            )
            .unwrap()
            .unwrap()
            .unwrap()
            .finished
        );
        let log = fs::read_to_string(
            fs::read_dir(session.setup.paths.audit_dir())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
        )
        .unwrap();
        assert!(log.contains("goal-plan"), "{log}");
        assert!(log.contains("goal-progress"), "{log}");
        assert!(!log.contains("drain the migration list"), "{log}");
        assert!(!log.contains("there are 9"), "{log}");
        session.close().unwrap();
    }

    #[test]
    fn a_progress_call_with_no_goal_says_so_instead_of_inventing_one() {
        let (_ws, _xdg, mut session) = session();
        let who = Principal::Plugin(PluginId::new("standard-goal").unwrap());
        let result = service(
            &mut session,
            &who,
            "call-1",
            GoalUpdate::Plan(vec!["a".into()]),
        )
        .unwrap();
        assert!(result.unwrap().is_none());
        session.close().unwrap();
    }
}
