use std::collections::BTreeMap;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::http::ModelInfo;
use super::{Api, Auth, CacheRetention, Price, ProviderConfig, Quota, routes_cache};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const PRESET_NAME: &str = "litellm";
pub const DEFAULT_KEY_ENV: &str = "LITELLM_API_KEY";

const NON_CHAT_MODES: &[&str] = &[
    "embedding",
    "image_generation",
    "audio_transcription",
    "audio_speech",
    "moderation",
    "rerank",
    "search",
    "ocr",
    "vector_store",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptCaching {
    #[default]
    Auto,
    Explicit,
    Off,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct LitellmTable {
    pub enabled: Option<bool>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub end_user: Option<String>,
    pub safety_identifier: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    pub redact_messages: Option<bool>,
    pub prompt_caching: Option<PromptCaching>,
    pub include_cost: Option<bool>,
    pub timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub keepalive_seconds: Option<f64>,
    pub num_retries: Option<u32>,
    pub priority: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum LitellmSetting {
    Enabled(bool),
    Table(Box<LitellmTable>),
}

impl LitellmSetting {
    pub fn enabled() -> Self {
        Self::Enabled(true)
    }

    pub fn merge(base: Option<&Self>, mine: Option<&Self>) -> Option<Self> {
        match (base, mine) {
            (None, None) => None,
            (Some(b), None) => Some(b.clone()),
            (None, Some(m)) => Some(m.clone()),
            (Some(_), Some(Self::Enabled(false))) => Some(Self::Enabled(false)),
            (Some(Self::Table(b)), Some(Self::Enabled(true))) => Some(Self::Table(b.clone())),
            (Some(Self::Enabled(_)), Some(Self::Enabled(true))) => Some(Self::Enabled(true)),
            (Some(Self::Enabled(_)), Some(Self::Table(m))) => Some(Self::Table(m.clone())),
            (Some(Self::Table(b)), Some(Self::Table(m))) => {
                let mut metadata = b.metadata.clone();
                metadata.extend(m.metadata.clone());
                Some(Self::Table(Box::new(LitellmTable {
                    enabled: m.enabled.or(b.enabled),
                    tags: if m.tags.is_empty() {
                        b.tags.clone()
                    } else {
                        m.tags.clone()
                    },
                    end_user: m.end_user.clone().or_else(|| b.end_user.clone()),
                    safety_identifier: m
                        .safety_identifier
                        .clone()
                        .or_else(|| b.safety_identifier.clone()),
                    metadata,
                    redact_messages: m.redact_messages.or(b.redact_messages),
                    prompt_caching: m.prompt_caching.or(b.prompt_caching),
                    include_cost: m.include_cost.or(b.include_cost),
                    timeout: m.timeout.or(b.timeout),
                    stream_timeout: m.stream_timeout.or(b.stream_timeout),
                    keepalive_seconds: m.keepalive_seconds.or(b.keepalive_seconds),
                    num_retries: m.num_retries.or(b.num_retries),
                    priority: m.priority.or(b.priority),
                })))
            }
        }
    }

    pub fn resolve(preset: Option<&Self>, user: Option<&Self>) -> Option<LitellmConfig> {
        let merged = Self::merge(preset, user)?;
        match merged {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(LitellmConfig::default()),
            Self::Table(t) => {
                if t.enabled == Some(false) {
                    return None;
                }
                let tags = t
                    .tags
                    .into_iter()
                    .map(|tag| tag.trim().to_owned())
                    .filter(|tag| !tag.is_empty())
                    .collect();
                let end_user = t
                    .end_user
                    .map(|u| u.trim().to_owned())
                    .filter(|u| !u.is_empty());
                let safety_identifier = t
                    .safety_identifier
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                Some(LitellmConfig {
                    tags,
                    end_user,
                    safety_identifier,
                    metadata: t.metadata,
                    redact_messages: t.redact_messages.unwrap_or(false),
                    prompt_caching: t.prompt_caching.unwrap_or_default(),
                    include_cost: t.include_cost.unwrap_or(true),
                    timeout: t.timeout.filter(|v| v.is_finite() && *v > 0.0),
                    stream_timeout: t.stream_timeout.filter(|v| v.is_finite() && *v > 0.0),
                    keepalive_seconds: t.keepalive_seconds.filter(|v| v.is_finite() && *v > 0.0),
                    num_retries: t.num_retries,
                    priority: t.priority,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LitellmConfig {
    pub tags: Vec<String>,
    pub end_user: Option<String>,
    pub safety_identifier: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub redact_messages: bool,
    pub prompt_caching: PromptCaching,
    pub include_cost: bool,
    pub timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub keepalive_seconds: Option<f64>,
    pub num_retries: Option<u32>,
    pub priority: Option<i32>,
}

impl Default for LitellmConfig {
    fn default() -> Self {
        Self {
            tags: Vec::new(),
            end_user: None,
            safety_identifier: None,
            metadata: BTreeMap::new(),
            redact_messages: false,
            prompt_caching: PromptCaching::Auto,
            include_cost: true,
            timeout: None,
            stream_timeout: None,
            keepalive_seconds: None,
            num_retries: None,
            priority: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFamily {
    Openai,
    Anthropic,
    Gemini,
    Other,
}

pub fn root_url(base_url: &str) -> &str {
    let trimmed = base_url.trim_end_matches('/');
    if let Some(root) = trimmed.strip_suffix("/openai/v1") {
        return root;
    }
    if let Some(root) = trimmed.strip_suffix("/v1") {
        return root;
    }
    trimmed
}

pub fn messages_url(base_url: &str) -> String {
    format!("{}/v1/messages", root_url(base_url))
}

pub fn model_info_url(base_url: &str) -> String {
    format!("{}/v1/model/info", root_url(base_url))
}

pub fn models_url(base_url: &str) -> String {
    format!("{}/v1/models", root_url(base_url))
}

pub fn key_info_url(base_url: &str) -> String {
    format!("{}/key/info", root_url(base_url))
}

pub fn classify_model(model: &str, underlying: Option<&str>) -> ModelFamily {
    if let Some(raw) = underlying {
        let family = classify_single(raw);
        if family != ModelFamily::Other {
            return family;
        }
    }
    classify_single(model)
}

fn classify_single(raw: &str) -> ModelFamily {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return ModelFamily::Other;
    }
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    if lower.starts_with("anthropic/")
        || lower == "anthropic"
        || lower.contains("anthropic.claude")
        || tail.starts_with("claude")
        || tail.contains("claude-")
    {
        return ModelFamily::Anthropic;
    }
    if lower.starts_with("gemini/")
        || lower == "gemini"
        || lower.starts_with("vertex_ai/gemini")
        || lower.starts_with("vertex_ai_beta/gemini")
        || tail.starts_with("gemini")
    {
        return ModelFamily::Gemini;
    }
    if tail.starts_with("gpt-oss") {
        return ModelFamily::Other;
    }
    if lower.starts_with("openai/")
        || lower == "openai"
        || lower.starts_with("azure/")
        || lower.starts_with("bedrock_mantle/openai.")
        || tail.starts_with("openai.gpt-")
        || tail.starts_with("gpt-")
        || tail.starts_with("codex")
        || is_o_series(tail)
    {
        return ModelFamily::Openai;
    }
    ModelFamily::Other
}

fn is_o_series(name: &str) -> bool {
    matches!(name, "o1" | "o3" | "o4")
        || name.starts_with("o1-")
        || name.starts_with("o3-")
        || name.starts_with("o4-")
}

pub fn uses_openai_prompt_cache(cfg: &ProviderConfig, underlying: Option<&str>) -> bool {
    if !routes_cache(cfg) {
        return false;
    }
    let Some(litellm) = &cfg.litellm else {
        return true;
    };
    if litellm.prompt_caching != PromptCaching::Auto {
        return false;
    }
    classify_model(&cfg.model, underlying) == ModelFamily::Openai
}

pub fn uses_explicit_cache_control(
    cfg: &ProviderConfig,
    underlying: Option<&str>,
    api: Api,
) -> bool {
    let Some(litellm) = &cfg.litellm else {
        return false;
    };
    match litellm.prompt_caching {
        PromptCaching::Off => false,
        PromptCaching::Explicit => matches!(api, Api::Openai | Api::Anthropic),
        PromptCaching::Auto => match api {
            Api::Openai => classify_model(&cfg.model, underlying) == ModelFamily::Anthropic,
            Api::Anthropic => classify_model(&cfg.model, underlying) != ModelFamily::Gemini,
            Api::OpenaiResponses | Api::ClaudeCode => false,
        },
    }
}

pub fn apply_openai_safety_identifier(
    body: &mut Value,
    cfg: &ProviderConfig,
    underlying: Option<&str>,
) {
    let Some(id) = cfg
        .litellm
        .as_ref()
        .and_then(|litellm| litellm.safety_identifier.as_deref())
    else {
        return;
    };
    if classify_model(&cfg.model, underlying) == ModelFamily::Openai {
        body["safety_identifier"] = id.into();
    }
}

pub fn cache_control_value(retention: CacheRetention) -> Value {
    match retention {
        CacheRetention::Short => json!({ "type": "ephemeral" }),
        CacheRetention::Long => json!({ "type": "ephemeral", "ttl": "1h" }),
    }
}

pub fn apply_openai_cache_control(body: &mut Value, retention: CacheRetention) {
    let cc = cache_control_value(retention);
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        if let Some(first) = messages.first_mut()
            && first["role"] == "system"
        {
            mark_openai_message(first, &cc);
        }
        if let Some(last) = messages
            .iter_mut()
            .skip(1)
            .rev()
            .find(|m| matches!(m["role"].as_str(), Some("user" | "tool")))
        {
            mark_openai_message(last, &cc);
        }
    }
    if let Some(last_tool) = body
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .and_then(|tools| tools.last_mut())
        && let Some(function) = last_tool.get_mut("function").and_then(Value::as_object_mut)
    {
        function.insert("cache_control".into(), cc);
    }
}

fn mark_openai_message(message: &mut Value, cc: &Value) {
    match message.get_mut("content") {
        Some(Value::String(text)) if !text.is_empty() => {
            let owned = text.clone();
            message["content"] = json!([{
                "type": "text",
                "text": owned,
                "cache_control": cc,
            }]);
        }
        Some(Value::Array(blocks)) => {
            if let Some(last) = blocks.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), cc.clone());
            }
        }
        _ => {}
    }
}

pub fn apply_anthropic_cache_control(body: &mut Value, retention: CacheRetention) {
    let cc = cache_control_value(retention);
    if let Some(map) = body.as_object_mut() {
        map.remove("cache_control");
    }
    match body.get_mut("system") {
        Some(Value::String(text)) if !text.is_empty() => {
            let owned = text.clone();
            body["system"] = json!([{
                "type": "text",
                "text": owned,
                "cache_control": cc,
            }]);
        }
        Some(Value::Array(blocks)) => {
            if let Some(last) = blocks.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), cc.clone());
            }
        }
        _ => {}
    }
    if let Some(last_tool) = body
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .and_then(|tools| tools.last_mut())
        .and_then(Value::as_object_mut)
    {
        last_tool.insert("cache_control".into(), cc.clone());
    }
    if let Some(last_block) = body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|messages| messages.last_mut())
        .and_then(|msg| msg.get_mut("content"))
        .and_then(Value::as_array_mut)
        .and_then(|blocks| blocks.last_mut())
        .and_then(Value::as_object_mut)
    {
        last_block.insert("cache_control".into(), cc);
    }
}

pub fn is_vendor_session_id(session: &str) -> bool {
    session.len() >= 8
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn next_request_id(session: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if session.is_empty() {
        format!("saddle-{ms:x}-{:x}-{seq}", process::id())
    } else {
        format!("saddle-{session}-{seq}")
    }
}

pub fn request_headers(
    provider_name: &str,
    config: &ProviderConfig,
    session: &str,
) -> Vec<(String, String)> {
    let Some(litellm) = &config.litellm else {
        return Vec::new();
    };
    let mut headers = Vec::new();
    if routes_cache(config) && !session.is_empty() {
        headers.push(("x-litellm-trace-id".to_owned(), session.to_owned()));
        headers.push(("x-litellm-session-id".to_owned(), session.to_owned()));
        if is_vendor_session_id(session) {
            headers.push(("x-saddle-session-id".to_owned(), session.to_owned()));
        }
    }
    headers.push(("x-request-id".to_owned(), next_request_id(session)));
    headers.push((
        "x-litellm-spend-logs-metadata".to_owned(),
        spend_logs_metadata(provider_name, session, &litellm.metadata),
    ));
    if litellm.include_cost {
        headers.push((
            "x-litellm-include-cost-in-streaming-usage".to_owned(),
            "true".to_owned(),
        ));
    }
    if !litellm.tags.is_empty() {
        headers.push(("x-litellm-tags".to_owned(), litellm.tags.join(",")));
    }
    if let Some(end_user) = &litellm.end_user {
        headers.push(("x-litellm-end-user-id".to_owned(), end_user.clone()));
    }
    if litellm.redact_messages {
        headers.push((
            "x-litellm-enable-message-redaction".to_owned(),
            "true".to_owned(),
        ));
    }
    if let Some(timeout) = litellm.timeout {
        headers.push(("x-litellm-timeout".to_owned(), timeout.to_string()));
    }
    if let Some(stream_timeout) = litellm.stream_timeout {
        headers.push((
            "x-litellm-stream-timeout".to_owned(),
            stream_timeout.to_string(),
        ));
    }
    if let Some(keepalive) = litellm.keepalive_seconds {
        headers.push((
            "x-litellm-keepalive-seconds".to_owned(),
            keepalive.to_string(),
        ));
    }
    if let Some(retries) = litellm.num_retries {
        headers.push(("x-litellm-num-retries".to_owned(), retries.to_string()));
    }
    if let Some(priority) = litellm.priority {
        headers.push(("x-litellm-priority".to_owned(), priority.to_string()));
    }
    headers
}

fn spend_logs_metadata(
    provider_name: &str,
    session: &str,
    extra: &BTreeMap<String, String>,
) -> String {
    let mut map = Map::new();
    map.insert("client".into(), "saddle".into());
    map.insert("client_version".into(), env!("CARGO_PKG_VERSION").into());
    if !provider_name.is_empty() {
        map.insert("provider".into(), provider_name.into());
    }
    if !session.is_empty() {
        map.insert("session_id".into(), session.into());
    }
    for (k, v) in extra {
        map.insert(k.clone(), v.clone().into());
    }
    Value::Object(map).to_string()
}

pub fn parse_model_info(v: &Value, not_chat: &[&str]) -> Vec<ModelInfo> {
    let Some(items) = v["data"].as_array() else {
        return Vec::new();
    };
    let mut by_id: BTreeMap<String, ModelInfo> = BTreeMap::new();
    for entry in items {
        let Some(id) = entry["model_name"]
            .as_str()
            .or_else(|| entry["id"].as_str())
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let info = &entry["model_info"];
        if let Some(mode) = info["mode"].as_str() {
            let lower_mode = mode.to_ascii_lowercase();
            if NON_CHAT_MODES.iter().any(|m| lower_mode == *m) {
                continue;
            }
        }
        let lower_id = id.to_ascii_lowercase();
        if not_chat.iter().any(|n| lower_id.contains(n)) {
            continue;
        }
        let context_window = info["max_input_tokens"]
            .as_u64()
            .or_else(|| info["max_tokens"].as_u64())
            .filter(|n| *n >= 1_000);
        let price = model_info_price(info);
        let underlying = entry["litellm_params"]["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| info["litellm_provider"].as_str().filter(|s| !s.is_empty()))
            .map(str::to_owned);
        by_id
            .entry(id.to_owned())
            .and_modify(|existing| {
                if existing.context_window.is_none() {
                    existing.context_window = context_window;
                }
                if existing.price.is_none() {
                    existing.price = price;
                }
                if existing.underlying.is_none() {
                    existing.underlying = underlying.clone();
                }
            })
            .or_insert(ModelInfo {
                id: id.to_owned(),
                context_window,
                price,
                underlying,
            });
    }
    by_id.into_values().collect()
}

fn model_info_price(info: &Value) -> Option<Price> {
    let input = info["input_cost_per_token"].as_f64().unwrap_or(0.0);
    let output = info["output_cost_per_token"].as_f64().unwrap_or(0.0);
    let cache_read = info["cache_read_input_token_cost"].as_f64();
    let cache_write = info["cache_creation_input_token_cost"].as_f64();
    let price = Price {
        input,
        output,
        cache_read,
        cache_write,
    };
    price.is_known().then_some(price)
}

pub fn merge_model_lists(from_models: Vec<ModelInfo>, from_info: Vec<ModelInfo>) -> Vec<ModelInfo> {
    if from_models.is_empty() {
        return from_info
            .into_iter()
            .filter(|m| !m.id.contains('*'))
            .collect();
    }
    let exact: BTreeMap<&str, &ModelInfo> = from_info
        .iter()
        .filter(|m| !m.id.contains('*'))
        .map(|m| (m.id.as_str(), m))
        .collect();
    let wildcards: Vec<(&str, &ModelInfo)> = from_info
        .iter()
        .filter_map(|m| m.id.strip_suffix('*').map(|prefix| (prefix, m)))
        .collect();
    from_models
        .into_iter()
        .map(|mut model| {
            let matched = exact.get(model.id.as_str()).copied().or_else(|| {
                wildcards
                    .iter()
                    .filter(|(prefix, _)| model.id.starts_with(prefix))
                    .max_by_key(|(prefix, _)| prefix.len())
                    .map(|(_, info)| *info)
            });
            if let Some(info) = matched {
                if model.context_window.is_none() {
                    model.context_window = info.context_window;
                }
                if model.price.is_none() {
                    model.price = info.price;
                }
                if model.underlying.is_none() {
                    model.underlying = info.underlying.clone();
                }
            }
            model
        })
        .collect()
}

pub fn key_info_quota(page: &Value) -> Option<(Quota, Option<f64>)> {
    let info = page.get("info").filter(|v| v.is_object())?;
    let spend = info["spend"].as_f64();
    let max_budget = info["max_budget"]
        .as_f64()
        .filter(|b| b.is_finite() && *b > 0.0);
    let reset = info["budget_reset_at"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if spend.is_none() && max_budget.is_none() {
        return None;
    }
    let (credits, percent) = match (spend, max_budget) {
        (Some(used), Some(cap)) => {
            let left = (cap - used).max(0.0);
            (Some(left), Some((left / cap) * 100.0))
        }
        (None, Some(cap)) => (Some(cap), Some(100.0)),
        _ => (None, None),
    };
    let quota = Quota {
        credits,
        percent,
        reset,
        tokens_limit: info["tpm_limit"].as_u64(),
        requests_limit: info["rpm_limit"].as_u64(),
        ..Quota::default()
    };
    Some((quota, spend))
}

pub fn cache_summary(config: &ProviderConfig, underlying: Option<&str>) -> Option<String> {
    let litellm = config.litellm.as_ref()?;
    let mut parts = Vec::new();
    if routes_cache(config) {
        parts.push("LiteLLM session and request headers".to_owned());
    } else {
        parts.push("LiteLLM request headers (session affinity off)".to_owned());
    }
    if uses_explicit_cache_control(config, underlying, config.api) {
        parts.push(match config.cache_retention {
            CacheRetention::Short => "block cache_control checkpoints".to_owned(),
            CacheRetention::Long => "block cache_control checkpoints (1h TTL)".to_owned(),
        });
    } else if uses_openai_prompt_cache(config, underlying) {
        parts.push("prompt_cache_key".to_owned());
        if config.auth == Auth::ApiKey && config.cache_retention == CacheRetention::Long {
            parts.push("24h retention".to_owned());
        }
    } else if litellm.prompt_caching == PromptCaching::Off {
        parts.push("body cache markers off".to_owned());
    } else if classify_model(&config.model, underlying) == ModelFamily::Gemini {
        parts.push("Gemini implicit caching".to_owned());
    }
    if litellm.safety_identifier.is_some()
        && classify_model(&config.model, underlying) == ModelFamily::Openai
    {
        parts.push("safety_identifier".to_owned());
    }
    if litellm.include_cost {
        parts.push("streaming cost".to_owned());
    }
    if !litellm.tags.is_empty() {
        parts.push(format!("tags {}", litellm.tags.join(",")));
    }
    if litellm.redact_messages {
        parts.push("message redaction".to_owned());
    }
    Some(parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config(api: Api, model: &str) -> ProviderConfig {
        ProviderConfig {
            api,
            base_url: "https://litellm.example.com/v1".into(),
            model: model.into(),
            api_key_env: Some(DEFAULT_KEY_ENV.into()),
            max_tokens: None,
            context_window: None,
            effort: None,
            temperature: None,
            price: None,
            usage_url: None,
            search_url: None,
            headers: BTreeMap::new(),
            key_header: None,
            cache_retention: CacheRetention::Short,
            cache_affinity: true,
            auth: Auth::ApiKey,
            oauth: None,
            litellm: Some(LitellmConfig::default()),
        }
    }

    #[test]
    fn root_url_normalizes_v1_and_openai_v1_suffixes() {
        assert_eq!(root_url("https://proxy.test"), "https://proxy.test");
        assert_eq!(root_url("https://proxy.test/"), "https://proxy.test");
        assert_eq!(root_url("https://proxy.test/v1"), "https://proxy.test");
        assert_eq!(root_url("https://proxy.test/v1/"), "https://proxy.test");
        assert_eq!(
            root_url("https://proxy.test/openai/v1"),
            "https://proxy.test"
        );
        assert_eq!(
            root_url("https://proxy.test/gw/v1"),
            "https://proxy.test/gw"
        );
        assert_eq!(
            messages_url("https://proxy.test/v1"),
            "https://proxy.test/v1/messages"
        );
        assert_eq!(
            model_info_url("https://proxy.test/v1"),
            "https://proxy.test/v1/model/info"
        );
        assert_eq!(
            key_info_url("https://proxy.test/v1"),
            "https://proxy.test/key/info"
        );
    }

    #[test]
    fn model_family_classification_covers_aliases_and_underlying_providers() {
        assert_eq!(
            classify_model("claude-sonnet-5", None),
            ModelFamily::Anthropic
        );
        assert_eq!(
            classify_model("bedrock/us.anthropic.claude-opus-4-6-v1", None),
            ModelFamily::Anthropic
        );
        assert_eq!(
            classify_model("team-fast", Some("anthropic/claude-sonnet-5")),
            ModelFamily::Anthropic
        );
        assert_eq!(classify_model("gpt-5.6", None), ModelFamily::Openai);
        assert_eq!(
            classify_model("corp-gpt", Some("azure/gpt-5.4")),
            ModelFamily::Openai
        );
        assert_eq!(classify_model("o3-mini", None), ModelFamily::Openai);
        assert_eq!(
            classify_model("gemini-3.8-flash", None),
            ModelFamily::Gemini
        );
        assert_eq!(
            classify_model("fast-gem", Some("vertex_ai/gemini-2.5-pro")),
            ModelFamily::Gemini
        );
        assert_eq!(classify_model("gpt-oss-120b", None), ModelFamily::Other);
        assert_eq!(classify_model("deepseek-v3", None), ModelFamily::Other);
    }

    #[test]
    fn prompt_caching_strategy_matches_each_provider_family() {
        let claude = base_config(Api::Openai, "claude-sonnet-5");
        assert!(uses_explicit_cache_control(&claude, None, Api::Openai));
        assert!(!uses_openai_prompt_cache(&claude, None));

        let gpt = base_config(Api::Openai, "gpt-5.6");
        assert!(!uses_explicit_cache_control(&gpt, None, Api::Openai));
        assert!(uses_openai_prompt_cache(&gpt, None));

        let gemini = base_config(Api::Openai, "gemini-2.5-pro");
        assert!(!uses_explicit_cache_control(&gemini, None, Api::Openai));
        assert!(!uses_openai_prompt_cache(&gemini, None));

        let gemini_anthropic = base_config(Api::Anthropic, "gemini-2.5-pro");
        assert!(!uses_explicit_cache_control(
            &gemini_anthropic,
            None,
            Api::Anthropic
        ));

        let alias_claude = base_config(Api::Openai, "team-model");
        assert!(uses_explicit_cache_control(
            &alias_claude,
            Some("bedrock/us.anthropic.claude-sonnet-5"),
            Api::Openai
        ));

        let mut forced = base_config(Api::Openai, "gemini-2.5-pro");
        forced.litellm.as_mut().unwrap().prompt_caching = PromptCaching::Explicit;
        assert!(uses_explicit_cache_control(&forced, None, Api::Openai));

        let mut off = base_config(Api::Openai, "claude-sonnet-5");
        off.litellm.as_mut().unwrap().prompt_caching = PromptCaching::Off;
        assert!(!uses_explicit_cache_control(&off, None, Api::Openai));
    }

    #[test]
    fn openai_cache_control_marks_system_last_tool_and_trailing_turn() {
        let mut body = json!({
            "model": "claude-sonnet-5",
            "messages": [
                {"role": "system", "content": "be helpful"},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "second"}
            ],
            "tools": [
                {"type": "function", "function": {"name": "a", "parameters": {}}},
                {"type": "function", "function": {"name": "b", "parameters": {}}}
            ]
        });
        apply_openai_cache_control(&mut body, CacheRetention::Long);
        let expected = json!({"type": "ephemeral", "ttl": "1h"});
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], expected);
        assert!(body["messages"][1].get("cache_control").is_none());
        assert_eq!(body["messages"][3]["content"][0]["cache_control"], expected);
        assert!(body["tools"][0]["function"].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["function"]["cache_control"], expected);
    }

    #[test]
    fn anthropic_cache_control_marks_blocks_and_drops_top_level() {
        let mut body = json!({
            "model": "claude-sonnet-5",
            "system": "be helpful",
            "cache_control": {"type": "ephemeral"},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}]}
            ],
            "tools": [
                {"name": "read", "input_schema": {}}
            ]
        });
        apply_anthropic_cache_control(&mut body, CacheRetention::Short);
        let expected = json!({"type": "ephemeral"});
        assert!(body.get("cache_control").is_none());
        assert_eq!(body["system"][0]["cache_control"], expected);
        assert_eq!(body["tools"][0]["cache_control"], expected);
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], expected);
    }

    #[test]
    fn litellm_headers_carry_session_request_id_metadata_and_optional_controls() {
        let mut cfg = base_config(Api::Openai, "claude-sonnet-5");
        let l = cfg.litellm.as_mut().unwrap();
        l.tags = vec!["team-a".into(), "prod".into()];
        l.end_user = Some("alice".into());
        l.metadata.insert("project".into(), "saddle".into());
        l.redact_messages = true;
        l.timeout = Some(120.0);
        l.stream_timeout = Some(30.0);
        l.keepalive_seconds = Some(15.0);
        l.num_retries = Some(2);
        l.priority = Some(1);

        let headers = request_headers("litellm", &cfg, "sess-12345678");
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("x-litellm-trace-id"), Some("sess-12345678"));
        assert_eq!(find("x-litellm-session-id"), Some("sess-12345678"));
        assert_eq!(find("x-saddle-session-id"), Some("sess-12345678"));
        assert!(find("x-request-id").is_some_and(|v| v.starts_with("saddle-sess-12345678-")));
        let meta: Value =
            serde_json::from_str(find("x-litellm-spend-logs-metadata").unwrap()).unwrap();
        assert_eq!(meta["client"], "saddle");
        assert_eq!(meta["provider"], "litellm");
        assert_eq!(meta["session_id"], "sess-12345678");
        assert_eq!(meta["project"], "saddle");
        assert_eq!(
            find("x-litellm-include-cost-in-streaming-usage"),
            Some("true")
        );
        assert_eq!(find("x-litellm-tags"), Some("team-a,prod"));
        assert_eq!(find("x-litellm-end-user-id"), Some("alice"));
        assert_eq!(find("x-litellm-enable-message-redaction"), Some("true"));
        assert_eq!(find("x-litellm-timeout"), Some("120"));
        assert_eq!(find("x-litellm-stream-timeout"), Some("30"));
        assert_eq!(find("x-litellm-keepalive-seconds"), Some("15"));
        assert_eq!(find("x-litellm-num-retries"), Some("2"));
        assert_eq!(find("x-litellm-priority"), Some("1"));
    }

    #[test]
    fn model_info_parses_windows_prices_and_merges_with_models_listing() {
        let info_json = json!({
            "data": [
                {
                    "model_name": "claude-sonnet-5",
                    "litellm_params": {"model": "anthropic/claude-sonnet-5"},
                    "model_info": {
                        "max_input_tokens": 200000,
                        "input_cost_per_token": 0.000003,
                        "output_cost_per_token": 0.000015,
                        "cache_read_input_token_cost": 0.0000003,
                        "cache_creation_input_token_cost": 0.00000375,
                        "mode": "chat"
                    }
                },
                {
                    "model_name": "text-embedding-3-small",
                    "litellm_params": {"model": "openai/text-embedding-3-small"},
                    "model_info": {
                        "max_input_tokens": 8192,
                        "mode": "embedding"
                    }
                },
                {
                    "model_name": "anthropic/*",
                    "litellm_params": {"model": "anthropic/*"},
                    "model_info": {
                        "max_input_tokens": 200000,
                        "litellm_provider": "anthropic"
                    }
                }
            ]
        });
        let info = parse_model_info(&info_json, &["embed"]);
        assert_eq!(info.len(), 2);
        let listed = vec![
            ModelInfo {
                id: "claude-sonnet-5".into(),
                context_window: None,
                price: None,
                underlying: None,
            },
            ModelInfo {
                id: "anthropic/claude-opus-5".into(),
                context_window: None,
                price: None,
                underlying: None,
            },
        ];
        let merged = merge_model_lists(listed, info);
        assert_eq!(merged[0].context_window, Some(200_000));
        assert_eq!(merged[0].price.unwrap().input, 3e-6);
        assert_eq!(merged[0].price.unwrap().cache_read, Some(3e-7));
        assert_eq!(merged[0].price.unwrap().cache_write, Some(3.75e-6));
        assert_eq!(
            merged[0].underlying.as_deref(),
            Some("anthropic/claude-sonnet-5")
        );
        assert_eq!(merged[1].context_window, Some(200_000));
        assert_eq!(merged[1].underlying.as_deref(), Some("anthropic/*"));
    }

    #[test]
    fn key_info_page_parses_budget_spend_and_reset() {
        let page = json!({
            "key": "sk-123",
            "info": {
                "spend": 25.0,
                "max_budget": 100.0,
                "budget_reset_at": "2026-12-01T00:00:00Z",
                "tpm_limit": 200000,
                "rpm_limit": 120
            }
        });
        let (quota, spent) = key_info_quota(&page).unwrap();
        assert_eq!(quota.credits, Some(75.0));
        assert_eq!(quota.percent, Some(75.0));
        assert_eq!(quota.reset.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(quota.tokens_limit, Some(200_000));
        assert_eq!(quota.requests_limit, Some(120));
        assert_eq!(spent, Some(25.0));
    }

    #[test]
    fn litellm_setting_deserializes_bool_and_table_and_merges() {
        #[derive(Deserialize)]
        struct Wrap {
            litellm: LitellmSetting,
        }
        let enabled: Wrap = toml::from_str("litellm = true").unwrap();
        assert_eq!(
            LitellmSetting::resolve(None, Some(&enabled.litellm)),
            Some(LitellmConfig::default())
        );
        let disabled: Wrap = toml::from_str("litellm = false").unwrap();
        assert_eq!(
            LitellmSetting::resolve(Some(&LitellmSetting::enabled()), Some(&disabled.litellm)),
            None
        );
        let table: Wrap = toml::from_str(
            r#"
[litellm]
tags = [" dev ", "", "prod"]
end-user = "alice"
safety-identifier = "abc123"
redact-messages = true
prompt-caching = "explicit"
include-cost = false
timeout = 90.0
"#,
        )
        .unwrap();
        let resolved =
            LitellmSetting::resolve(Some(&LitellmSetting::enabled()), Some(&table.litellm))
                .unwrap();
        assert_eq!(resolved.tags, ["dev", "prod"]);
        assert_eq!(resolved.end_user.as_deref(), Some("alice"));
        assert_eq!(resolved.safety_identifier.as_deref(), Some("abc123"));
        assert!(resolved.redact_messages);
        assert_eq!(resolved.prompt_caching, PromptCaching::Explicit);
        assert!(!resolved.include_cost);
        assert_eq!(resolved.timeout, Some(90.0));
    }
}
