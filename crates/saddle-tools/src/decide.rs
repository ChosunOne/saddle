use serde_json::{Value, json};

#[cfg(target_arch = "wasm32")]
use saddle_sdk::decisions::evaluate;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool};

const MAX_QUESTIONS: usize = 400;
const MAX_CHOICES: usize = 255;
const MAX_LEVELS: usize = 10;
const EXPECTED_SHAPE: &str =
    "decide expects only OpenAI input and a questions array, or TypeSafe state and a questions map";

#[cfg(target_arch = "wasm32")]
pub struct Decide;

fn openai_questions_schema() -> Value {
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
    })
}

fn typesafe_questions_schema() -> Value {
    let content = json!({"type": ["string", "object", "array"]});
    let nullable_content = json!({"type": ["string", "object", "array", "null"]});
    let question = |kind, explanation, criteria: Value, required| {
        json!({
            "type": "object", "description": explanation,
            "properties": {
                "type": {"type": "string", "const": kind},
                "instructions": nullable_content,
                "criteria": criteria,
            },
            "required": if required { json!(["type", "criteria"]) } else { json!(["type"]) },
            "additionalProperties": false,
        })
    };
    json!({
        "type": "object", "minProperties": 1, "maxProperties": MAX_QUESTIONS,
        "description": "TypeSafe questions keyed by the names to use in the answer",
        "propertyNames": {"minLength": 1},
        "additionalProperties": {"oneOf": [
            question("noul", "Estimate the probability of a yes answer", json!({
                "type": ["object", "null"],
                "properties": {"true": nullable_content, "false": nullable_content},
                "additionalProperties": false,
            }), false),
            question("choice", "Select an option by name", json!({
                "type": "object", "minProperties": 1, "maxProperties": MAX_CHOICES,
                "additionalProperties": nullable_content,
                "description": "Option names with their descriptions; null uses the name alone",
            }), true),
            question("score", "Rate against ordered levels", json!({
                "type": "array", "minItems": 1, "maxItems": MAX_LEVELS,
                "items": content,
                "description": "Ordered descriptions of score levels, starting at zero",
            }), true),
        ]},
    })
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "input": {"type": "string", "description": "OpenAI text evidence; use with a questions array"},
            "state": {
                "type": ["string", "object", "array"],
                "description": "TypeSafe text or structured JSON evidence; use with a questions map",
            },
            "questions": {"oneOf": [openai_questions_schema(), typesafe_questions_schema()]},
        },
        "required": ["questions"],
        "additionalProperties": false,
        "if": {"properties": {"questions": {"type": "array"}}},
        "then": {"required": ["input"], "properties": {"state": false}},
        "else": {"required": ["state"], "properties": {"input": false}},
    })
}

fn valid_openai_question(question: &Value) -> bool {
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

fn validate_openai_questions(questions: &Value) -> Result<(), String> {
    let Some(questions) = questions
        .as_array()
        .filter(|questions| (1..=MAX_QUESTIONS).contains(&questions.len()))
    else {
        return Err(format!(
            "decide expects between 1 and {MAX_QUESTIONS} questions"
        ));
    };
    if let Some(index) = questions
        .iter()
        .position(|question| !valid_openai_question(question))
    {
        return Err(format!(
            "invalid decide question {}: expected a text-only predicate, choice, or score question",
            index + 1
        ));
    }
    Ok(())
}

fn typesafe_content(value: &Value) -> bool {
    value.is_string() || value.is_object() || value.is_array()
}

fn nullable_typesafe_content(value: &Value) -> bool {
    value.is_null() || typesafe_content(value)
}

fn valid_typesafe_question(question: &Value) -> bool {
    let Some(fields) = question.as_object() else {
        return false;
    };
    if !fields
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "instructions" | "criteria"))
        || !fields
            .get("instructions")
            .is_none_or(nullable_typesafe_content)
    {
        return false;
    }
    let criteria = fields.get("criteria");
    match fields.get("type").and_then(Value::as_str) {
        Some("noul") => criteria.is_none_or(|criteria| {
            criteria.is_null()
                || criteria.as_object().is_some_and(|criteria| {
                    criteria.iter().all(|(key, value)| {
                        matches!(key.as_str(), "true" | "false") && nullable_typesafe_content(value)
                    })
                })
        }),
        Some("choice") => criteria.and_then(Value::as_object).is_some_and(|criteria| {
            (1..=MAX_CHOICES).contains(&criteria.len())
                && criteria.values().all(nullable_typesafe_content)
        }),
        Some("score") => criteria.and_then(Value::as_array).is_some_and(|criteria| {
            (1..=MAX_LEVELS).contains(&criteria.len()) && criteria.iter().all(typesafe_content)
        }),
        _ => false,
    }
}

fn validate_typesafe_questions(questions: &Value) -> Result<(), String> {
    let Some(questions) = questions
        .as_object()
        .filter(|questions| (1..=MAX_QUESTIONS).contains(&questions.len()))
    else {
        return Err(format!(
            "decide expects a map of 1 to {MAX_QUESTIONS} named TypeSafe questions"
        ));
    };
    if let Some((name, _)) = questions
        .iter()
        .find(|(name, question)| name.is_empty() || !valid_typesafe_question(question))
    {
        return Err(format!(
            "invalid decide question {name:?}: expected a named TypeSafe noul, choice, or score question"
        ));
    }
    Ok(())
}

fn run(
    arguments: &str,
    evaluate: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    let fields = value
        .as_object()
        .filter(|fields| fields.len() == 2)
        .ok_or(EXPECTED_SHAPE)?;
    let questions = fields.get("questions").ok_or(EXPECTED_SHAPE)?;
    if fields.get("input").is_some_and(Value::is_string) {
        validate_openai_questions(questions)?;
    } else if fields.get("state").is_some_and(typesafe_content) {
        validate_typesafe_questions(questions)?;
    } else {
        return Err(EXPECTED_SHAPE.into());
    }
    evaluate(arguments)
}

#[cfg(target_arch = "wasm32")]
impl Tool for Decide {
    fn describe() -> Definition {
        Definition {
            name: "decide".into(),
            description: "Evaluate explicitly supplied evidence using the backend selected in protected configuration. For OpenAI, send text input and an array of predicate, choice, or score questions. For TypeSafe, send text or structured JSON state and a map of named noul, choice, or score questions; no image assets or box questions. Returns decision answers without acting on them."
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
    fn schema_exposes_only_the_two_agent_payloads() {
        let schema = schema();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["questions"]));
        assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
        assert_eq!(schema["properties"]["input"]["type"], "string");
        assert_eq!(
            schema["properties"]["state"]["type"],
            json!(["string", "object", "array"])
        );
        assert_eq!(schema["if"]["properties"]["questions"]["type"], "array");
        assert_eq!(
            schema["then"],
            json!({"required": ["input"], "properties": {"state": false}})
        );
        assert_eq!(
            schema["else"],
            json!({"required": ["state"], "properties": {"input": false}})
        );
        let variants = schema["properties"]["questions"]["oneOf"]
            .as_array()
            .unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["type"], "array");
        assert_eq!(variants[1]["type"], "object");
        for (items, kinds) in [
            (
                &variants[0]["items"]["oneOf"],
                ["predicate", "choice", "score"],
            ),
            (
                &variants[1]["additionalProperties"]["oneOf"],
                ["noul", "choice", "score"],
            ),
        ] {
            let items = items.as_array().unwrap();
            assert_eq!(items.len(), kinds.len());
            for (item, kind) in items.iter().zip(kinds) {
                assert_eq!(item["properties"]["type"]["const"], kind);
                assert_eq!(item["additionalProperties"], false);
            }
        }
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

    #[test]
    fn typesafe_questions_accept_native_shapes_and_preserve_raw_json() {
        let arguments = r#"{"state":{"ticket":["Charged twice",2,false,null]},"questions":{
            "billing":{"type":"noul","instructions":["About billing?"],"criteria":{"true":{"mentions":"charges"},"false":null}},
            "confirmed":{"type":"noul","instructions":null,"criteria":null},
            "department":{"type":"choice","criteria":{"billing":{"details":["charges",2]},"other":null}},
            "urgency":{"type":"score","instructions":{"task":"Rate urgency"},"criteria":[["Can wait"],{"window":"Today"}]}
        }}"#;
        let response = r#"{"answers":{"billing":{"type":"noul","noul":0.98}}}"#;
        assert_eq!(
            run(arguments, |sent| {
                assert_eq!(sent, arguments);
                Ok(response.into())
            }),
            Ok(response.into())
        );
        for state in [json!("text"), json!(["text", 5, null])] {
            let arguments = json!({"state": state, "questions": {
                "q": {"type": "choice", "criteria": {"only": null}},
                "r": {"type": "score", "criteria": ["Single level"]},
            }})
            .to_string();
            assert!(run(&arguments, |_| Ok("ok".into())).is_ok());
        }
    }

    #[test]
    fn rejects_overrides_mixed_payloads_and_non_native_typesafe_fields() {
        for arguments in [
            r#"{"state":"text","questions":{"q":{"type":"noul"}},"provider":"typesafe"}"#,
            r#"{"state":"text","questions":{"q":{"type":"noul"}},"model":"override"}"#,
            r#"{"state":"photo","questions":{"q":{"type":"noul"}},"assets":{"photo":{"type":"image"}}}"#,
            r#"{"state":"text","input":"text","questions":{"q":{"type":"noul"}}}"#,
            r#"{"input":"text","questions":{"q":{"type":"noul"}}}"#,
            r#"{"state":"text","questions":[{"type":"predicate","instructions":"test"}]}"#,
            r#"{"state":false,"questions":{"q":{"type":"noul"}}}"#,
            r#"{"state":null,"questions":{"q":{"type":"noul"}}}"#,
            r#"{"state":"text","questions":{}}"#,
            r#"{"state":"text","questions":{"":{"type":"noul"}}}"#,
            r#"{"state":"photo","questions":{"q":{"type":"box","instructions":"Locate it"}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"noul","name":"old"}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"noul","instructions":true}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"noul","criteria":{"other":"no"}}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"choice"}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"choice","criteria":{}}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"choice","criteria":{"label":1}}}}"#,
            r#"{"state":"text","questions":{"q":{"type":"score","criteria":[null]}}}"#,
        ] {
            assert!(
                run(arguments, |_| panic!("must not call decisions")).is_err(),
                "{arguments}"
            );
        }
    }
}
