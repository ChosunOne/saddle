use std::collections::BTreeMap;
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
use crate::provider::Usage;
use crate::provider::decisions::{Backend, resolve, send};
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

fn body(text: &str, limit: usize, backend: Backend, model: &str) -> Result<Vec<u8>> {
    if text.len() > limit {
        bail!("decision request exceeds configured model input limit");
    }
    let payload = match backend {
        Backend::Openai => openai_body(text, model)?,
        Backend::Typesafe => typesafe_body(text, model)?,
    };
    let bytes = to_vec(&payload)?;
    if bytes.len() > limit {
        bail!("decision request exceeds configured model input limit");
    }
    Ok(bytes)
}

fn openai_body(text: &str, model: &str) -> Result<Value> {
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
    Ok(json!({"model":model,"input":input.input,"questions":input.questions}))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SystemOne {
    state: Value,
    questions: BTreeMap<String, SystemOneQuestion>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SystemOneQuestion {
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Value::is_null", default)]
    instructions: Value,
    #[serde(skip_serializing_if = "Value::is_null", default)]
    criteria: Value,
}

fn structured(value: &Value) -> bool {
    value.is_object() || value.is_array() || value.is_string()
}

fn typesafe_body(text: &str, model: &str) -> Result<Value> {
    let request: SystemOne = from_str(text)?;
    if !structured(&request.state) || !(1..=400).contains(&request.questions.len()) {
        bail!("TypeSafe requires state and 1 to 400 named questions");
    }
    for (name, question) in &request.questions {
        let criteria = &question.criteria;
        let optional_description = |value: &Value| value.is_null() || structured(value);
        let valid = match question.kind.as_str() {
            "noul" => {
                criteria.is_null()
                    || criteria.as_object().is_some_and(|map| {
                        map.iter().all(|(key, value)| {
                            matches!(key.as_str(), "true" | "false") && optional_description(value)
                        })
                    })
            }
            "choice" => criteria.as_object().is_some_and(|map| {
                (1..=255).contains(&map.len()) && map.values().all(optional_description)
            }),
            "score" => criteria.as_array().is_some_and(|items| {
                (1..=10).contains(&items.len()) && items.iter().all(structured)
            }),
            _ => false,
        };
        if name.is_empty() || !valid || !optional_description(&question.instructions) {
            bail!("invalid TypeSafe question");
        }
    }
    Ok(json!({"model":model,"state":request.state,"questions":request.questions}))
}

pub(super) fn evaluate(
    session: &mut Session,
    who: &Principal,
    call: &str,
    text: &str,
    deadline: Instant,
) -> Result<Result<String, String>> {
    let limits = &session.setup.tool_limits;
    let max_reply = limits.model_reply_bytes.min(limits.plugin_output_bytes);
    let user = match UserConfig::load(&session.setup.paths.user_config()) {
        Ok(user) => user,
        Err(_) => return Ok(Err("could not load protected decision settings".into())),
    };
    let backend = user.decisions.provider;
    let auth = if backend == Backend::Openai {
        match AuthStore::load(&session.setup.paths.auth_store()) {
            Ok(auth) => auth,
            Err(_) => return Ok(Err("could not load the OpenAI credential store".into())),
        }
    } else {
        AuthStore::default()
    };
    let target = match resolve(
        &user.decisions,
        backend,
        &user.providers,
        auth.key("openai"),
    ) {
        Ok(target) => target,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let bytes = match body(text, limits.model_input_bytes, backend, &target.model) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(Err(match backend {
            Backend::Openai => "invalid or oversized OpenAI decision request; supply input text and a questions array of predicate, choice or score questions",
            Backend::Typesafe => "invalid or oversized TypeSafe decision request; supply state and a named questions object of noul, choice or score questions",
        }.into())),
    };
    let requested_model = target.model.clone();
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
        let result = timeout::using(Some(end), || send(&target, &bytes, max_reply, false));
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
    let model = result["model"]
        .as_str()
        .filter(|name| name.len() <= 128)
        .unwrap_or(&requested_model);
    let provider = backend.name();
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
            json!({"operation":"decide-complete","call_id":call,"provider":provider,"model":model,"usage":usage,"reserved_tokens":reserve}),
            "decision usage accounted; remote work cannot be recalled")?;
        session.extensions.usage.push(Used {
            principal: who.to_string(),
            call_id: call.into(),
            provider: provider.into(),
            model: model.into(),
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
    use super::{Backend, Value, body};
    use crate::provider::decisions::DEFAULT_MODEL;
    use serde_json::{from_slice, json};

    #[test]
    fn decision_tool_host_accepts_only_explicit_text_and_questions() {
        let input = json!({"input":"evidence","questions":[
            {"type":"predicate","name":"test","instructions":"Did it happen?"}
        ]});
        let bytes = body(&input.to_string(), 1024, Backend::Openai, DEFAULT_MODEL).unwrap();
        let expected =
            json!({"model":DEFAULT_MODEL,"input":input["input"],"questions":input["questions"]});
        assert_eq!(from_slice::<Value>(&bytes).unwrap(), expected);
        assert!(body(&input.to_string(), 10, Backend::Openai, DEFAULT_MODEL).is_err());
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
            assert!(
                body(&invalid.to_string(), 1024, Backend::Openai, DEFAULT_MODEL).is_err(),
                "{invalid}"
            );
        }
    }
}
