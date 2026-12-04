#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Output, configure_limits};
use serde::Deserialize;
use serde_json::from_str;

pub(crate) fn arguments<'a, T: Deserialize<'a>>(input: &'a str) -> Result<T, String> {
    from_str(input).map_err(|error| format!("invalid arguments: {error}"))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn output(result: Result<String, String>) -> Output {
    output_with_status(result.map(|text| (text, true)))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn output_with_status(result: Result<(String, bool), String>) -> Output {
    let (text, ok) = result.unwrap_or_else(|text| (text, false));
    Output {
        text,
        is_error: !ok,
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn with_limits<T>(run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    configure_limits()?;
    run()
}

pub(crate) fn prefix(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}
