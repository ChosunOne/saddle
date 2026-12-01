use std::collections::BTreeMap;
use std::env;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::{Value, from_slice, from_str, to_vec};
use ureq::http::Response;
use ureq::{Agent, Body};

use super::http::error_message;
use super::{Api, Auth, ProviderEntry, available_key, endpoint, request_headers};
use crate::tools::timeout;

pub const DEFAULT_MODEL: &str = "gpt-6-luna";

pub const TYPESAFE_KEY_ENV: &str = "TYPESAFE_API_KEY";
pub const TYPESAFE_AUTH_ID: &str = "decisions:typesafe";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Openai,
    Typesafe,
}

impl Backend {
    pub fn auth_id(self) -> &'static str {
        match self {
            Self::Typesafe => TYPESAFE_AUTH_ID,
            Self::Openai => self.name(),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Typesafe => "typesafe",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Settings {
    pub provider: Backend,
    pub base_url: Option<String>,
    pub model: Option<String>,
}

pub struct Target {
    pub backend: Backend,
    pub model: String,
    base: String,
    headers: Vec<(String, String)>,
}

pub fn resolve(
    settings: &Settings,
    backend: Backend,
    providers: &BTreeMap<String, ProviderEntry>,
    stored_key: Option<&str>,
) -> Result<Target> {
    let (base, headers, default_model) = match backend {
        Backend::Openai => {
            let config = endpoint("openai", providers)?;
            if config.api != Api::Openai || config.auth != Auth::ApiKey {
                bail!("decisions require the OpenAI API-key provider, not a ChatGPT login");
            }
            let key = available_key(&config, stored_key);
            if let (None, Some(var)) = (&key, &config.api_key_env) {
                bail!("no OpenAI API key: set {var} or run `saddle login openai`");
            }
            let headers = request_headers(&config, key.as_deref());
            (config.base_url, headers, DEFAULT_MODEL)
        }
        Backend::Typesafe => {
            let key = env::var(TYPESAFE_KEY_ENV)
                .ok()
                .filter(|key| !key.trim().is_empty())
                .or_else(|| {
                    stored_key
                        .filter(|key| !key.trim().is_empty())
                        .map(str::to_owned)
                })
                .context(
                    "no TypeSafe API key: set TYPESAFE_API_KEY or run `saddle login typesafe`",
                )?;
            let base = settings
                .base_url
                .as_deref()
                .unwrap_or("https://api.typesafe.ai/v1")
                .trim_end_matches('/')
                .to_owned();
            (
                base,
                vec![("authorization".into(), format!("Bearer {key}"))],
                "jev-latest",
            )
        }
    };
    let model = if backend == Backend::Typesafe {
        settings.model.as_deref().unwrap_or(default_model)
    } else {
        default_model
    };
    if model.trim().is_empty() {
        bail!("decision model must be a nonempty string");
    }
    Ok(Target {
        backend,
        model: model.into(),
        base,
        headers,
    })
}

pub fn request(bytes: &[u8], target: &Target) -> Result<Value> {
    let mut body: Value = from_slice(bytes).context("invalid decision request JSON")?;
    let fields = body
        .as_object_mut()
        .context("decision request must be a JSON object")?;
    let model = fields
        .entry("model")
        .or_insert_with(|| target.model.clone().into());
    if !model.as_str().is_some_and(|m| !m.trim().is_empty()) {
        bail!("decision model must be a nonempty string");
    }
    let (field, questions_ok) = match target.backend {
        Backend::Openai => (
            "input",
            fields
                .get("questions")
                .and_then(Value::as_array)
                .is_some_and(|q| (1..=400).contains(&q.len()) && q.iter().all(Value::is_object)),
        ),
        Backend::Typesafe => {
            if fields.contains_key("assets") {
                bail!("TypeSafe image assets are not supported");
            }
            (
                "state",
                fields
                    .get("questions")
                    .and_then(Value::as_object)
                    .is_some_and(|q| {
                        !q.is_empty()
                            && q.values().all(|question| {
                                matches!(
                                    question["type"].as_str(),
                                    Some("noul" | "choice" | "score")
                                )
                            })
                    }),
            )
        }
    };
    if !matches!(
        fields.get(field),
        Some(Value::String(_) | Value::Array(_) | Value::Object(_))
    ) {
        bail!("decision {field} must be a string, object, or array");
    }
    if !questions_ok {
        match target.backend {
            Backend::Openai => bail!("decision questions must be an array of 1 to 400 objects"),
            Backend::Typesafe => {
                bail!(
                    "TypeSafe questions must be a nonempty object of named noul, choice, or score questions"
                )
            }
        }
    }
    Ok(body)
}

pub fn create(target: &Target, body: &Value) -> Result<Value> {
    send(target, &to_vec(body)?, 8 * 1024 * 1024, true)
}

fn agent() -> Result<Agent> {
    Ok(Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(timeout::remaining(Duration::from_secs(60))?))
        .user_agent(concat!("saddle/", env!("CARGO_PKG_VERSION")))
        .build()
        .into())
}

pub fn list_models(target: &Target) -> Result<Value> {
    let client = agent()?;
    let mut request = client.get(format!("{}/models", target.base));
    for (name, value) in &target.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.call().context("listing TypeSafe models")?;
    let result = read_response(target, response, 8 * 1024 * 1024, true)?;
    if !result["models"].is_array() {
        bail!("TypeSafe model list is missing a models array");
    }
    Ok(result)
}

pub fn send(
    target: &Target,
    bytes: &[u8],
    response_bytes: usize,
    include_error_body: bool,
) -> Result<Value> {
    let path = match target.backend {
        Backend::Openai => "decisions",
        Backend::Typesafe => "systemone",
    };
    let client = agent()?;
    let mut req = client
        .post(format!("{}/{path}", target.base))
        .header("content-type", "application/json");
    for (name, value) in &target.headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let response = req.send(bytes).context("posting the decision request")?;
    let result = read_response(target, response, response_bytes, include_error_body)?;
    match target.backend {
        Backend::Openai if !result["answers"].is_array() => {
            bail!("decision response is missing an answers array")
        }
        Backend::Typesafe if !result["answers"].is_object() => {
            bail!("TypeSafe response is missing an answers object")
        }
        _ => Ok(result),
    }
}

fn read_response(
    target: &Target,
    mut response: Response<Body>,
    limit: usize,
    include_error_body: bool,
) -> Result<Value> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let provider = target.backend.name();
        if !include_error_body {
            bail!("{provider} decisions returned {status}");
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .unwrap_or_default();
        bail!(
            "{provider} decisions returned {status}: {}",
            error_message(&text)
        );
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(limit as u64)
        .read_to_string()
        .context("reading the decision response")?;
    from_str(&text).context("invalid decision response JSON")
}
