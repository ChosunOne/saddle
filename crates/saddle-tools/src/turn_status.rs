use crate::guest::arguments as parse_arguments;
#[cfg(target_arch = "wasm32")]
use crate::guest::output;
use saddle_sdk::Definition;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::turn_status::status;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Output, Tool};
use serde_json::{Value, json};

#[cfg(target_arch = "wasm32")]
pub struct TurnStatus;

fn definition() -> Definition {
    Definition {
        name: "turn_status".into(),
        description: "Read the current turn’s elapsed time, estimated context tokens and window, and any already-observed provider quota, such as hourly and weekly remaining amounts. Does not contact the provider.".into(),
        input_schema: json!({"type":"object","properties":{},"additionalProperties":false})
            .to_string(),
    }
}

fn run(arguments: &str, status: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    let value: Value = parse_arguments(arguments)?;
    if !value.as_object().is_some_and(|fields| fields.is_empty()) {
        return Err("turn_status expects an empty object".into());
    }
    status()
}

#[cfg(target_arch = "wasm32")]
impl Tool for TurnStatus {
    fn describe() -> Definition {
        definition()
    }

    fn invoke(arguments: String) -> Output {
        output(run(&arguments, status))
    }
}

#[cfg(test)]
mod tests {
    use super::{definition, run};
    use serde_json::{Value, from_str, json};

    #[test]
    fn schema_declares_no_arguments() {
        let tool = definition();
        assert_eq!(tool.name, "turn_status");
        assert_eq!(
            from_str::<Value>(&tool.input_schema).unwrap(),
            json!({"type":"object","properties":{},"additionalProperties":false})
        );
    }

    #[test]
    fn invalid_arguments_never_request_status() {
        for arguments in ["", "{", "null", "[]", "false", r#"{"section":"usage"}"#] {
            assert!(run(arguments, || panic!("must not request turn status")).is_err());
        }
    }

    #[test]
    fn empty_object_preserves_host_text_and_errors() {
        let report = r#"{"limit":null}"#;
        assert_eq!(run(" { } ", || Ok(report.into())), Ok(report.into()));
        assert_eq!(
            run("{}", || Err("turn status is unavailable".into())),
            Err("turn status is unavailable".into())
        );
    }
}
