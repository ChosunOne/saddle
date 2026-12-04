use crate::guest::{arguments as parse_arguments, prefix};
#[cfg(target_arch = "wasm32")]
use crate::guest::{output, with_limits};
use saddle_limits as budgets;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool, http_get};
use saddle_sdk::{Header, HttpRequest, HttpResponse};
use serde::Deserialize;
#[cfg(target_arch = "wasm32")]
use serde_json::json;
use std::collections::BTreeMap;
use std::str::from_utf8;

pub struct Fetch;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

pub fn fetch_with(
    arguments: &str,
    mut get: impl FnMut(HttpRequest) -> Result<HttpResponse, String>,
) -> Result<String, String> {
    let args: Arguments = parse_arguments(arguments)?;
    let reply = get(HttpRequest {
        url: args.url,
        headers: args
            .headers
            .into_iter()
            .map(|(name, value)| Header { name, value })
            .collect(),
    })?;
    let content_type = reply
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-type"))
        .map(|h| h.value.as_str())
        .unwrap_or_default();
    let body = match from_utf8(&reply.body) {
        Ok(text) => text,
        Err(error) if reply.truncated && error.error_len().is_none() => {
            from_utf8(&reply.body[..error.valid_up_to()]).map_err(|_| "HTTP body is not UTF-8")?
        }
        Err(_) => return Err("HTTP body is not UTF-8 text".into()),
    };
    let shown = prefix(body, budgets::presentation_bytes());
    let mut text = format!(
        "{}{sep}{content_type}\n\n{shown}",
        reply.status,
        sep = if content_type.is_empty() { "" } else { " " },
    );
    if reply.truncated || shown.len() < body.len() {
        text.push_str("\n\n(body truncated at configured capture/presentation limit)");
    }
    if text.len() > budgets::plugin_output_bytes() {
        return Err("HTTP presentation exceeds limit".into());
    }
    Ok(text)
}

#[cfg(target_arch = "wasm32")]
impl Tool for Fetch {
    fn describe() -> Definition {
        Definition {name:"fetch".into(),description:"GET a known HTTP(S) URL through delegated net grants. Every redirect is independently authorized; headers are removed on cross-origin redirects. Secrets belong in headers, never query strings; only header names are audited. Returns status, content type and UTF-8 text. Capture and presentation budgets are host-configurable; labels truncation. Private addresses require explicit reach in both parent and plugin grants. Use websearch to discover URLs.".into(),input_schema:json!({"type":"object","properties":{"url":{"type":"string"},"headers":{"type":"object","additionalProperties":{"type":"string"}}},"required":["url"],"additionalProperties":false}).to_string()}
    }
    fn invoke(arguments: String) -> Output {
        output(with_limits(|| {
            fetch_with(&arguments, |request| http_get(&request))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requested_text_and_truncation_are_presented_without_binary_fallback() {
        let result = fetch_with(r#"{"url":"https://example.test"}"#, |_| {
            Ok(HttpResponse {
                status: 404,
                headers: vec![],
                body: b"missing".to_vec(),
                truncated: false,
            })
        })
        .unwrap();
        assert_eq!(result, "404\n\nmissing");
        assert!(
            fetch_with(r#"{"url":"https://example.test"}"#, |_| Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: vec![255],
                truncated: false
            }))
            .is_err()
        );
    }
}
