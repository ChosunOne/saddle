use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, from_slice, from_str, to_vec};
use ureq::Agent;

use super::http::error_message;
use super::{Api, Auth, ProviderConfig, available_key, request_headers};
use crate::tools::timeout;

pub const DEFAULT_MODEL: &str = "gpt-6-luna";

pub fn request(bytes: &[u8]) -> Result<Value> {
    let mut body: Value = from_slice(bytes).context("invalid decision request JSON")?;
    let fields = body
        .as_object_mut()
        .context("decision request must be a JSON object")?;
    let model = fields
        .entry("model")
        .or_insert_with(|| DEFAULT_MODEL.into());
    if !model.as_str().is_some_and(|m| !m.trim().is_empty()) {
        bail!("decision model must be a nonempty string");
    }
    if !matches!(
        fields.get("input"),
        Some(Value::String(_) | Value::Array(_) | Value::Object(_))
    ) {
        bail!("decision input must be a string, object, or array");
    }
    if !fields
        .get("questions")
        .and_then(Value::as_array)
        .is_some_and(|q| (1..=400).contains(&q.len()) && q.iter().all(Value::is_object))
    {
        bail!("decision questions must be an array of 1 to 400 objects");
    }
    Ok(body)
}

pub fn create(config: &ProviderConfig, stored_key: Option<&str>, body: &Value) -> Result<Value> {
    send(config, stored_key, &to_vec(body)?, 8 * 1024 * 1024, true)
}

pub fn send(
    config: &ProviderConfig,
    stored_key: Option<&str>,
    bytes: &[u8],
    response_bytes: usize,
    include_error_body: bool,
) -> Result<Value> {
    if config.api != Api::Openai || config.auth != Auth::ApiKey {
        bail!("decisions require the OpenAI API-key provider, not a ChatGPT login");
    }
    let key = available_key(config, stored_key);
    if let (None, Some(var)) = (&key, &config.api_key_env) {
        bail!("no OpenAI API key: set {var} or run `saddle login openai`");
    }
    let headers = request_headers(config, key.as_deref());
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(timeout::remaining(Duration::from_secs(60))?))
        .user_agent(concat!("saddle/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let url = format!("{}/decisions", config.base_url);
    let mut req = agent.post(&url).header("content-type", "application/json");
    for (name, value) in &headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let mut response = req.send(bytes).context("posting the decision request")?;
    let status = response.status();
    if !status.is_success() {
        if !include_error_body {
            bail!("openai decisions returned {}", status.as_u16());
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .unwrap_or_default();
        bail!(
            "openai decisions returned {}: {}",
            status.as_u16(),
            error_message(&text)
        );
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(response_bytes as u64)
        .read_to_string()
        .context("reading the decision response")?;
    let result: Value = from_str(&text).context("invalid decision response JSON")?;
    if !result["answers"].is_array() {
        bail!("decision response is missing an answers array");
    }
    Ok(result)
}
