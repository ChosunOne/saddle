use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use saddle_cap::{Principal, Scope};
use saddle_policy::{Kind, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_str, json, to_vec};

use super::model::Used;
use crate::auth::AuthStore;
use crate::cancel;
use crate::config::UserConfig;
use crate::provider::decisions::{DEFAULT_MODEL, send};
use crate::provider::{Usage, endpoint};
use crate::session::Session;
use crate::tasks;
use crate::tools::timeout;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Input {
    input: String,
    questions: Vec<Question>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Question {
    Predicate {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        instructions: String,
    },
    Choice {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        instructions: String,
        choices: Vec<Choice>,
    },
    Score {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        instructions: String,
        levels: Vec<Level>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ChoiceValue {
    Label(String),
    Boolean(bool),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    value: ChoiceValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Level {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

fn body(text: &str, limit: usize) -> Result<Vec<u8>> {
    if text.len() > limit {
        bail!("decision request exceeds configured model input limit");
    }
    let input: Input = from_str(text)?;
    if !(1..=400).contains(&input.questions.len())
        || input.questions.iter().any(|question| match question {
            Question::Predicate { .. } => false,
            Question::Choice { choices, .. } => !(2..=255).contains(&choices.len()),
            Question::Score { levels, .. } => !(2..=10).contains(&levels.len()),
        })
    {
        bail!("invalid decision question count, choices or score levels");
    }
    let bytes =
        to_vec(&json!({"model":DEFAULT_MODEL,"input":input.input,"questions":input.questions}))?;
    if bytes.len() > limit {
        bail!("decision request exceeds configured model input limit");
    }
    Ok(bytes)
}

pub(super) fn evaluate(
    session: &mut Session,
    who: &Principal,
    call: &str,
    text: &str,
    deadline: Instant,
) -> Result<Result<String, String>> {
    let limits = &session.setup.tool_limits;
    let bytes = match body(text, limits.model_input_bytes) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(Err("invalid or oversized decision request; supply text and 1 to 400 predicate, choice or score questions".into())),
    };
    let max_reply = limits.model_reply_bytes.min(limits.plugin_output_bytes);
    let config = match UserConfig::load(&session.setup.paths.user_config())
        .and_then(|user| endpoint("openai", &user.providers))
    {
        Ok(config) => config,
        Err(_) => {
            return Ok(Err(
                "could not load the protected OpenAI provider settings".into()
            ));
        }
    };
    let auth = match AuthStore::load(&session.setup.paths.auth_store()) {
        Ok(auth) => auth,
        Err(_) => return Ok(Err("could not load the OpenAI credential store".into())),
    };
    let reserve = (bytes.len() as u64).saturating_add(32);
    let admission = Request::ModelReserve {
        tokens: reserve,
        cost: None,
    };
    let decision = session.engine.decide(who, &admission);
    session
        .audit
        .decision_for_call(who, &admission, &decision, call)?;
    if !decision.allow {
        return Ok(Err(decision.explanation));
    }
    let end = timeout::deadline().map_or(deadline, |limit| deadline.min(limit));
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let result = timeout::using(Some(end), || {
            send(&config, auth.key("openai"), &bytes, max_reply, false)
        });
        let _ = tx.send(result);
    });
    let result = loop {
        tasks::service(session)?;
        if cancel::requested() || Instant::now() >= end {
            return Ok(Err(
                "decision request cancelled or timed out; reservation retained".into(),
            ));
        }
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(Ok(result)) => break result,
            Ok(Err(error)) => {
                return Ok(Err(format!(
                    "decision request failed; reservation retained: {error}"
                )));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Ok(Err(
                    "decision request worker stopped; reservation retained".into()
                ));
            }
        }
    };
    let usage = &result["usage"];
    if let Some(input) = usage["input_tokens"].as_u64().filter(|input| *input > 0) {
        let detail = &usage["input_tokens_details"];
        let cache_read = count(&detail["cached_tokens"]).min(input);
        let cache_write = count(&detail["cache_write_tokens"]).min(input - cache_read);
        let output = count(&usage["output_tokens"]);
        let total = input.saturating_add(output);
        session.engine.settle_model(who, reserve, None, total, None);
        let usage = Usage {
            input: input - cache_read - cache_write,
            output,
            cache_read,
            cache_write,
        };
        session.audit.event(Kind::Decision, Some(who), Some(Scope::ModelInvoke), Some(true),
            json!({"operation":"decide-complete","call_id":call,"model":DEFAULT_MODEL,"usage":usage,"reserved_tokens":reserve}),
            "decision usage accounted; remote work cannot be recalled")?;
        session.extensions.usage.push(Used {
            principal: who.to_string(),
            call_id: call.into(),
            provider: "openai".into(),
            model: DEFAULT_MODEL.into(),
            usage,
            cost: None,
            reasoning_tokens: 0,
        });
    }
    let json = result.to_string();
    if json.len() > max_reply {
        return Ok(Err("decision result exceeds configured reply limit".into()));
    }
    Ok(Ok(json))
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_MODEL, Value, body};
    use serde_json::{from_slice, json};

    #[test]
    fn decision_tool_host_accepts_only_explicit_text_and_questions() {
        let input = json!({"input":"evidence","questions":[
            {"type":"predicate","name":"test","instructions":"Did it happen?"}
        ]});
        let bytes = body(&input.to_string(), 1024).unwrap();
        let expected =
            json!({"model":DEFAULT_MODEL,"input":input["input"],"questions":input["questions"]});
        assert_eq!(from_slice::<Value>(&bytes).unwrap(), expected);
        assert!(body(&input.to_string(), 10).is_err());
        for (field, value) in [
            ("model", json!("other")),
            (
                "input",
                json!([{"type":"input_image","image_url":"https://example.test/a"}]),
            ),
            (
                "questions",
                json!([{"type":"predicate","instructions":[{"type":"input_image","image_url":"https://example.test/a"}]}]),
            ),
        ] {
            let mut invalid = input.clone();
            invalid[field] = value;
            assert!(body(&invalid.to_string(), 1024).is_err(), "{invalid}");
        }
    }
}
