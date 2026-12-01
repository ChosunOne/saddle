use serde_json::{Value, json};

#[cfg(target_arch = "wasm32")]
use saddle_sdk::decisions::evaluate;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool};

const MAX_QUESTIONS: usize = 400;
const MAX_CHOICES: usize = 255;
const MAX_LEVELS: usize = 10;

#[cfg(target_arch = "wasm32")]
pub struct Decide;

fn schema() -> Value {
    let question = |kind, explanation, option: Option<(&str, Value)>| {
        let mut properties = json!({
            "type": {"type": "string", "const": kind},
            "name": {"type": "string", "description": "Optional unique name echoed in the answer"},
            "instructions": {"type": "string", "description": "Text describing what to evaluate"},
        });
        let mut required = vec!["type", "instructions"];
        if let Some((field, options)) = option {
            properties[field] = options;
            required.push(field);
        }
        json!({
            "type": "object", "description": explanation, "properties": properties,
            "required": required, "additionalProperties": false,
        })
    };
    json!({
        "type": "object",
        "properties": {
            "input": {"type": "string", "description": "Text evidence shared by all questions"},
            "questions": {
                "type": "array", "minItems": 1, "maxItems": MAX_QUESTIONS,
                "items": {"oneOf": [
                    question("predicate", "Estimate the probability of a condition", None),
                    question("choice", "Select one of the supplied values", Some(("choices", json!({
                        "type": "array", "minItems": 2, "maxItems": MAX_CHOICES,
                        "items": {
                            "type": "object",
                            "properties": {
                                "value": {"type": ["string", "boolean"]},
                                "description": {"type": "string"},
                            },
                            "required": ["value"], "additionalProperties": false,
                        },
                    })))),
                    question("score", "Rate against ordered levels", Some(("levels", json!({
                        "type": "array", "minItems": 2, "maxItems": MAX_LEVELS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string"},
                                "description": {"type": "string"},
                            },
                            "required": ["label"], "additionalProperties": false,
                        },
                    })))),
                ]},
            },
        },
        "required": ["input", "questions"],
        "additionalProperties": false,
    })
}

fn valid_question(question: &Value) -> bool {
    let Some(fields) = question.as_object() else {
        return false;
    };
    let kind = fields.get("type").and_then(Value::as_str);
    let options = match kind {
        Some("predicate") => None,
        Some("choice") => Some(("choices", "value", MAX_CHOICES)),
        Some("score") => Some(("levels", "label", MAX_LEVELS)),
        _ => return false,
    };
    fields.get("instructions").is_some_and(Value::is_string)
        && fields.get("name").is_none_or(Value::is_string)
        && fields.keys().all(|key| {
            matches!(key.as_str(), "type" | "name" | "instructions")
                || options.is_some_and(|(field, _, _)| key == field)
        })
        && options.is_none_or(|(field, required, max)| {
            fields
                .get(field)
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    (2..=max).contains(&items.len())
                        && items.iter().all(|item| {
                            item.as_object().is_some_and(|item| {
                                item.keys()
                                    .all(|key| key == required || key == "description")
                                    && item.get("description").is_none_or(Value::is_string)
                                    && item.get(required).is_some_and(|value| {
                                        value.is_string()
                                            || (required == "value" && value.is_boolean())
                                    })
                            })
                        })
                })
        })
}

fn run(
    arguments: &str,
    evaluate: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    if !value.as_object().is_some_and(|fields| fields.len() == 2) || !value["input"].is_string() {
        return Err("decide expects only a text input and a questions array".into());
    }
    let Some(questions) = value["questions"]
        .as_array()
        .filter(|questions| (1..=MAX_QUESTIONS).contains(&questions.len()))
    else {
        return Err(format!(
            "decide expects between 1 and {MAX_QUESTIONS} questions"
        ));
    };
    if let Some(index) = questions
        .iter()
        .position(|question| !valid_question(question))
    {
        return Err(format!(
            "invalid decide question {}: expected a text-only predicate, choice, or score question",
            index + 1
        ));
    }
    evaluate(arguments)
}

#[cfg(target_arch = "wasm32")]
impl Tool for Decide {
    fn describe() -> Definition {
        Definition {
            name: "decide".into(),
            description: "Evaluate explicitly supplied text with predicate, choice, or score questions. The text and questions are sent to the configured OpenAI API-key Decisions endpoint. Returns decision answers; executes no actions based on them."
                .into(),
            input_schema: schema().to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        match run(&arguments, evaluate) {
            Ok(text) => Output {
                text,
                is_error: false,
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
    use super::{run, schema};
    use serde_json::json;

    #[test]
    fn schema_exposes_only_text_and_typed_questions() {
        let schema = schema();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["input", "questions"]));
        assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
        assert_eq!(schema["properties"]["input"]["type"], "string");
        let items = schema["properties"]["questions"]["items"]["oneOf"]
            .as_array()
            .unwrap();
        for (item, kind) in items.iter().zip(["predicate", "choice", "score"]) {
            assert_eq!(item["properties"]["type"]["const"], kind);
            assert_eq!(item["additionalProperties"], false);
        }
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn valid_questions_are_forwarded_and_the_host_result_is_preserved() {
        let arguments = r#"{"input":"evidence","questions":[
            {"type":"predicate","instructions":"Does it apply?"},
            {"type":"choice","name":"option","instructions":"Which?","choices":[{"value":"other"},{"value":false,"description":"None"}]},
            {"type":"score","instructions":"How severe?","levels":[{"label":"low"},{"label":"high"}]}
        ]}"#;
        let response = r#"{"answers":[{"type":"refusal"}]}"#;
        assert_eq!(
            run(arguments, |sent| {
                assert_eq!(sent, arguments);
                Ok(response.into())
            }),
            Ok(response.into())
        );
        assert_eq!(
            run(arguments, |_| Err("unavailable".into())),
            Err("unavailable".into())
        );
    }

    #[test]
    fn malformed_arguments_never_call_the_host() {
        for arguments in [
            r#"{"input":[],"questions":[{"type":"predicate","instructions":"test"}]}"#,
            r#"{"input":"text","questions":[{"type":"predicate","instructions":"test"}],"model":"override"}"#,
            r#"{"input":"text","questions":[{"type":"predicate","instructions":"test"}],"prompt_cache_key":"extra"}"#,
            r#"{"input":"text","questions":[]}"#,
            r#"{"input":"text","questions":[{"type":"refusal","instructions":"test"}]}"#,
            r#"{"input":"text","questions":[{"type":"predicate","instructions":[{"type":"input_image","image_url":"https://example.test/"}]}]}"#,
            r#"{"input":"text","questions":[{"type":"choice","instructions":"test","choices":[{"value":1},{"value":"ok"}]}]}"#,
            r#"{"input":"text","questions":[{"type":"score","instructions":"test","levels":[{"label":"one"}]}]}"#,
        ] {
            assert!(
                run(arguments, |_| panic!("must not call decisions")).is_err(),
                "{arguments}"
            );
        }
    }
}
