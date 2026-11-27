use serde_json::Value;

#[cfg(target_arch = "wasm32")]
use saddle_sdk::diagnostics::check;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool};
#[cfg(target_arch = "wasm32")]
use serde_json::json;

#[cfg(target_arch = "wasm32")]
pub struct SaddleCheck;

fn run(arguments: &str, check: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    if !value.as_object().is_some_and(|fields| fields.is_empty()) {
        return Err("saddle_check expects an empty object".into());
    }
    check()
}

#[cfg(target_arch = "wasm32")]
impl Tool for SaddleCheck {
    fn describe() -> Definition {
        Definition {
            name: "saddle_check".into(),
            description: "Get a bounded local diagnostics report for the current session, similar \
                          to CLI saddle check but without network, quota or terminal probes. \
                          The report does not include secrets."
                .into(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false})
                .to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        match run(&arguments, check) {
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
    use super::run;

    #[test]
    fn only_an_empty_object_can_request_the_report() {
        for arguments in ["", "null", "[]", r#"{"section":"tools"}"#] {
            assert!(run(arguments, || panic!("must not call diagnostics")).is_err());
        }
        assert_eq!(run("{}", || Ok("report".into())), Ok("report".into()));
        assert_eq!(
            run("{}", || Err("unavailable".into())),
            Err("unavailable".into())
        );
    }
}
