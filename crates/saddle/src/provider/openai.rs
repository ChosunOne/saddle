use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::{
    Api, Conversation, Image, Item, Part, Provider, ProviderConfig, Reply, Sink, Stop, ToolCall,
    Usage, block_message, http, litellm, set_prompt_cache_fields,
};
use super::{Cancelled, SUMMARY_INTRO, sse};

pub fn complete(p: &Provider, conv: &Conversation<'_>, sink: &mut dyn Sink) -> Result<Reply> {
    let url = format!("{}/chat/completions", p.config.base_url);
    let headers = p.request_headers_for(conv.session);
    let events = http::stream(p, url, headers, &body_for(&p.config, p.underlying(), conv))?;
    read_stream(events, sink)
}

#[cfg(test)]
pub fn body(cfg: &ProviderConfig, conv: &Conversation<'_>) -> Value {
    body_for(cfg, None, conv)
}

pub fn body_for(cfg: &ProviderConfig, underlying: Option<&str>, conv: &Conversation<'_>) -> Value {
    let tools: Vec<Value> = conv
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": { "name": t.name, "description": t.description, "parameters": t.schema },
            })
        })
        .collect();
    let mut body = Value::Object(Map::from_iter([
        ("model".into(), cfg.model.as_str().into()),
        ("stream".into(), true.into()),
        ("stream_options".into(), json!({ "include_usage": true })),
        (
            "messages".into(),
            Value::Array(messages(conv.system, conv.items)),
        ),
    ]));
    set_prompt_cache_fields(&mut body, cfg, underlying, conv.session);
    litellm::apply_openai_safety_identifier(&mut body, cfg, underlying);
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    if let Some(n) = cfg.max_tokens {
        body["max_tokens"] = n.into();
    }
    if let Some(temperature) = cfg.temperature {
        body["temperature"] = temperature.into();
    }
    if let Some(effort) = &cfg.effort {
        body["reasoning_effort"] = effort.as_str().into();
    }
    if litellm::uses_explicit_cache_control(cfg, underlying, Api::Openai) {
        litellm::apply_openai_cache_control(&mut body, cfg.cache_retention);
    }
    body
}

pub fn messages(system: &str, items: &[Item]) -> Vec<Value> {
    let mut out = vec![json!({ "role": "system", "content": system })];
    for item in items {
        match item {
            Item::Contribution(value) => out.push(json!({"role":"user","content":value.content})),
            Item::User(text) => out.push(json!({ "role": "user", "content": text })),
            Item::Attached { text, images } => {
                let mut content = vec![json!({ "type": "text", "text": text })];
                content.extend(images.iter().map(image_part));
                out.push(block_message("user", content));
            }
            Item::Summary(text) => out.push(json!({
                "role": "user",
                "content": format!("{SUMMARY_INTRO}{text}"),
            })),
            Item::ToolResults(results) => {
                let mut images: Vec<Value> = Vec::new();
                for r in results {
                    let content = if r.content.trim().is_empty() && !r.images.is_empty() {
                        "(see the attached image)"
                    } else {
                        r.content.as_str()
                    };
                    out.push(json!({ "role": "tool", "tool_call_id": r.id, "content": content }));
                    if images.is_empty() && !r.images.is_empty() {
                        images.push(json!({
                            "type": "text",
                            "text": "Image(s) from the tool result:",
                        }));
                    }
                    images.extend(r.images.iter().map(image_part));
                }
                if !images.is_empty() {
                    out.push(block_message("user", images));
                }
            }
            Item::Assistant(parts) => {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                let calls: Vec<Value> = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Call(c) => Some(json!({
                            "id": c.id,
                            "type": "function",
                            "function": {
                                "name": c.name,
                                "arguments": c.input.as_ref().map_or_else(|_| "{}".to_owned(), Value::to_string),
                            },
                        })),
                        _ => None,
                    })
                    .collect();
                if text.is_empty() && calls.is_empty() {
                    continue;
                }
                let mut msg = json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { text.into() },
                });
                if !calls.is_empty() {
                    msg["tool_calls"] = calls.into();
                }
                let reasoning: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Native {
                            api: Api::Openai,
                            block,
                        } => block["reasoning_content"].as_str(),
                        _ => None,
                    })
                    .collect();
                if !reasoning.is_empty() {
                    msg["reasoning_content"] = reasoning.into();
                }
                out.push(msg);
            }
        }
    }
    out
}

fn image_part(image: &Image) -> Value {
    Value::Object(Map::from_iter([
        ("type".into(), "image_url".into()),
        (
            "image_url".into(),
            Value::Object(Map::from_iter([("url".into(), image.data_url().into())])),
        ),
    ]))
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

pub fn read_stream(mut events: impl sse::Events, sink: &mut dyn Sink) -> Result<Reply> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls: BTreeMap<u64, PendingCall> = BTreeMap::new();
    let mut finish = String::new();
    let mut usage = Usage::default();
    let mut cost: Option<f64> = None;
    let mut reasoning_tokens = 0;
    let mut model = String::new();
    let mut done = false;

    while let Some(ev) = events.next(sink)? {
        if sink.cancelled() {
            return Err(Cancelled.into());
        }
        if ev.data.trim() == "[DONE]" {
            done = true;
            break;
        }
        let chunk: Value = serde_json::from_str(&ev.data)
            .with_context(|| format!("unreadable stream chunk: {}", ev.data))?;
        if let Some(err) = chunk.get("error") {
            bail!(
                "{}",
                err["message"]
                    .as_str()
                    .map_or_else(|| err.to_string(), str::to_owned)
            );
        }
        if model.is_empty() {
            model = chunk["model"].as_str().unwrap_or_default().to_owned();
        }
        if chunk["usage"].is_object() {
            let u = &chunk["usage"];
            let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
            let cached = u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
                .or_else(|| u["cache_read_input_tokens"].as_u64())
                .unwrap_or(0);
            let openai_write = u["prompt_tokens_details"]["cache_write_tokens"].as_u64();
            let creation_write = u["prompt_tokens_details"]["cache_creation_tokens"]
                .as_u64()
                .or_else(|| u["cache_creation_input_tokens"].as_u64());
            usage.cache_read = cached;
            usage.cache_write = openai_write.or(creation_write).unwrap_or(0);
            usage.input = match (openai_write, creation_write) {
                (None, Some(created)) => prompt.saturating_sub(cached).saturating_sub(created),
                _ => prompt.saturating_sub(cached),
            };
            usage.output = u["completion_tokens"].as_u64().unwrap_or(usage.output);
            reasoning_tokens = u["completion_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .unwrap_or(0);
            if let Some(reported_cost) = u["cost"].as_f64().filter(|c| c.is_finite() && *c >= 0.0) {
                cost = Some(reported_cost);
            }
        }
        let Some(choice) = chunk["choices"].get(0) else {
            continue;
        };
        let delta = &choice["delta"];
        if let Some(r) = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str())
        {
            sink.reasoning(r);
            reasoning.push_str(r);
        }
        if let Some(s) = delta["content"].as_str() {
            sink.text(s);
            text.push_str(s);
        }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let pending = calls.entry(tc["index"].as_u64().unwrap_or(0)).or_default();
            if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) {
                pending.id = id.to_owned();
            }
            if let Some(name) = tc["function"]["name"].as_str().filter(|s| !s.is_empty())
                && pending.name.is_empty()
            {
                pending.name = name.to_owned();
            }
            if let Some(args) = tc["function"]["arguments"].as_str() {
                pending.arguments.push_str(args);
            }
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            finish = f.to_owned();
        }
    }
    if !done && finish.is_empty() {
        bail!("the reply stream ended without a finish reason");
    }

    let mut parts = Vec::new();
    if !reasoning.is_empty() {
        parts.push(Part::Native {
            api: Api::Openai,
            block: json!({ "reasoning_content": reasoning }),
        });
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    for (index, c) in calls {
        let input = if c.arguments.trim().is_empty() {
            Ok(json!({}))
        } else {
            match serde_json::from_str::<Value>(&c.arguments) {
                Ok(v) if v.is_object() => Ok(v),
                _ => Err(c.arguments),
            }
        };
        parts.push(Part::Call(ToolCall {
            id: if c.id.is_empty() {
                format!("call_{index}")
            } else {
                c.id
            },
            name: c.name,
            input,
        }));
    }
    let stop = match finish.as_str() {
        "stop" => Stop::EndTurn,
        "tool_calls" | "function_call" => Stop::ToolUse,
        "length" => Stop::MaxTokens,
        "content_filter" => Stop::Refusal,
        _ => Stop::Other,
    };
    Ok(Reply {
        parts,
        stop,
        stop_raw: finish,
        model,
        usage,
        cost: cost.or_else(|| events.header_cost()),
        reasoning_tokens,
        dropped_reasoning: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Image;
    use crate::provider::LitellmConfig;
    use crate::provider::ToolDef;
    use crate::provider::{Api, Auth, CacheRetention, ToolResult};

    #[test]
    fn a_formula_is_sent_as_the_tex_and_never_as_a_picture() {
        let formula = "$$\\oint \\mathbf{B} \\cdot d\\mathbf{l} = \\mu_0 I$$";
        let items = [
            Item::User(format!("is this right? {formula}")),
            Item::Assistant(vec![Part::Text(format!("it is: {formula}"))]),
        ];
        let m = messages("sys", &items);
        assert_eq!(m[1]["content"], format!("is this right? {formula}"));
        assert_eq!(m[2]["content"], format!("it is: {formula}"));
        assert!(!json!(m).to_string().contains("image_url"));
    }

    fn config(base_url: &str) -> ProviderConfig {
        ProviderConfig {
            api: Api::Openai,
            base_url: base_url.into(),
            model: "m".into(),
            api_key_env: None,
            max_tokens: None,
            context_window: None,
            effort: None,
            temperature: None,
            price: None,
            usage_url: None,
            search_url: None,
            headers: Default::default(),
            key_header: None,
            cache_retention: Default::default(),
            cache_affinity: false,
            auth: Auth::ApiKey,
            oauth: None,
            litellm: None,
        }
    }

    #[test]
    fn a_request_to_openai_carries_the_cache_key_and_no_other_server_does() {
        let items = [Item::User("hello".into())];
        let conv = |session: &'static str| Conversation {
            system: "s",
            tools: &[],
            items: &items,
            session,
        };
        let sent = body(&config("https://api.openai.com/v1"), &conv("s1"));
        assert_eq!(sent["prompt_cache_key"], "s1");
        assert_eq!(
            sent.get("prompt_cache_retention"),
            None,
            "short is the default: the field is left out"
        );

        let long = ProviderConfig {
            cache_retention: CacheRetention::Long,
            ..config("https://api.openai.com/v1")
        };
        assert_eq!(body(&long, &conv("s1"))["prompt_cache_retention"], "24h");
        let signed_in = ProviderConfig {
            auth: Auth::Oauth,
            ..long
        };
        assert_eq!(
            body(&signed_in, &conv("s1")).get("prompt_cache_retention"),
            None
        );

        let other = ProviderConfig {
            cache_retention: CacheRetention::Long,
            ..config("https://api.synthetic.new/openai/v1")
        };
        let sent = body(&other, &conv("s1"));
        assert_eq!(sent.get("prompt_cache_key"), None);
        assert_eq!(sent.get("prompt_cache_retention"), None);

        assert_eq!(
            body(&config("https://api.openai.com/v1"), &conv("")).get("prompt_cache_key"),
            None
        );
    }

    #[test]
    fn an_attached_image_is_sent_as_a_data_url_beside_its_text() {
        let image = Image {
            media_type: "image/jpeg".into(),
            data: "BBBB".into(),
            name: "cat.jpg".into(),
            width: 10,
            height: 20,
        };
        let items = [Item::Attached {
            text: "describe".into(),
            images: vec![image],
        }];
        let msgs = messages("sys", &items);
        let user = &msgs[1];
        assert_eq!(user["role"], "user");
        let content = user["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/jpeg;base64,BBBB"
        );
        assert!(msgs.iter().any(|m| m["role"] == "user"));
    }

    #[test]
    fn a_tool_result_image_travels_in_the_user_message_after_it() {
        let image = Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
            name: "shot.png".into(),
            width: 2,
            height: 3,
        };
        let items = [Item::ToolResults(vec![ToolResult {
            provenance: None,
            id: "c1".into(),
            content: "the screenshot".into(),
            is_error: false,
            diff: None,
            images: vec![image],
        }])];
        let msgs = messages("sys", &items);
        let tool = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert_eq!(tool["content"], "the screenshot");
        assert_eq!(tool["tool_call_id"], "c1");
        let after = msgs.iter().find(|m| m["role"] == "user").unwrap();
        let content = after["content"].as_array().unwrap();
        assert!(content[0]["text"].as_str().unwrap().contains("tool result"));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn a_picture_with_no_words_still_gets_a_tool_message() {
        let image = Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
            name: "shot.png".into(),
            width: 1,
            height: 1,
        };
        let items = [Item::ToolResults(vec![ToolResult {
            provenance: None,
            id: "c1".into(),
            content: "  ".into(),
            is_error: false,
            diff: None,
            images: vec![image],
        }])];
        let msgs = messages("sys", &items);
        let tool = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(tool["content"].as_str().unwrap().contains("attached image"));
    }

    struct Collect(String);
    impl Sink for Collect {
        fn text(&mut self, s: &str) {
            self.0.push_str(s)
        }
        fn note(&mut self, _: &str) {}
    }

    fn sse(chunks: &[Value]) -> String {
        let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        s.push_str("data: [DONE]\n\n");
        s
    }

    #[test]
    fn stream_with_text_and_tool_calls_split_across_chunks() {
        let stream = sse(&[
            json!({"model":"deepseek-chat","choices":[{"index":0,"delta":{"role":"assistant","content":"Look"}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"ing."}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read","arguments":""}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":" \"a.txt\"}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"name":"bash","arguments":"{\"command\": \"ls\"}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":9,"prompt_cache_hit_tokens":20}}),
        ]);
        let mut sink = Collect(String::new());
        let reply = read_stream(sse::Reader::new(stream.as_bytes()), &mut sink).unwrap();
        assert_eq!(sink.0, "Looking.");
        assert_eq!(reply.stop, Stop::ToolUse);
        assert_eq!(reply.model, "deepseek-chat");
        assert_eq!(
            reply.usage,
            Usage {
                input: 10,
                output: 9,
                cache_read: 20,
                cache_write: 0
            }
        );
        assert_eq!(
            reply.parts,
            vec![
                Part::Text("Looking.".into()),
                Part::Call(ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    input: Ok(json!({"path":"a.txt"}))
                }),
                Part::Call(ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: Ok(json!({"command":"ls"}))
                }),
            ]
        );
    }

    #[test]
    fn reasoning_is_sent_back_for_every_turn() {
        let stream = sse(&[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"think "}}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning":"more"}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
        let reply = read_stream(
            sse::Reader::new(stream.as_bytes()),
            &mut Collect(String::new()),
        )
        .unwrap();
        let thinking = Part::Native {
            api: Api::Openai,
            block: json!({"reasoning_content": "think more"}),
        };
        assert_eq!(reply.parts[0], thinking);

        let earlier = Item::Assistant(vec![thinking.clone(), Part::Text("old".into())]);
        let current = Item::Assistant(reply.parts.clone());
        let items = vec![
            Item::User("one".into()),
            earlier,
            Item::User("two".into()),
            current,
        ];
        let m = messages("s", &items);
        assert_eq!(m[2]["reasoning_content"], "think more");
        assert_eq!(m[4]["reasoning_content"], "think more");
    }

    #[test]
    fn a_cache_write_is_counted() {
        let stream = sse(&[
            json!({"choices":[{"index":0,"delta":{"content":"x"}}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":100,"cache_write_tokens":800}}}),
        ]);
        let reply = read_stream(
            sse::Reader::new(stream.as_bytes()),
            &mut Collect(String::new()),
        )
        .unwrap();
        assert_eq!(reply.usage.cache_read, 100);
        assert_eq!(reply.usage.cache_write, 800);
        assert_eq!(reply.usage.input, 900, "input stays the uncached part");
    }

    #[test]
    fn the_part_of_the_output_that_was_thinking_is_read() {
        let stream = sse(&[
            json!({"choices":[{"index":0,"delta":{"content":"x"}}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":900,
                "completion_tokens_details":{"reasoning_tokens":850}}}),
        ]);
        let reply = read_stream(
            sse::Reader::new(stream.as_bytes()),
            &mut Collect(String::new()),
        )
        .unwrap();
        assert_eq!(reply.reasoning_tokens, 850);
        assert_eq!(
            reply.usage.output, 900,
            "the split is part of output, not instead of it"
        );
    }

    #[test]
    fn errors_and_truncated_streams_fail() {
        let s = "data: {\"error\":{\"message\":\"model not found\"}}\n\n";
        let e =
            read_stream(sse::Reader::new(s.as_bytes()), &mut Collect(String::new())).unwrap_err();
        assert_eq!(e.to_string(), "model not found");
        let s = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
        assert!(read_stream(sse::Reader::new(s.as_bytes()), &mut Collect(String::new())).is_err());
    }

    #[test]
    fn history_renders_as_chat_messages() {
        let items = vec![
            Item::User("hi".into()),
            Item::Assistant(vec![
                Part::Native {
                    api: Api::Anthropic,
                    block: json!({"type":"thinking"}),
                },
                Part::Call(ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    input: Ok(json!({"path":"a"})),
                }),
                Part::Call(ToolCall {
                    id: "c2".into(),
                    name: "bash".into(),
                    input: Err("{bad".into()),
                }),
            ]),
            Item::ToolResults(vec![
                ToolResult {
                    provenance: None,
                    id: "c1".into(),
                    content: "text".into(),
                    images: Vec::new(),
                    is_error: false,
                    diff: None,
                },
                ToolResult {
                    provenance: None,
                    id: "c2".into(),
                    content: "bad input".into(),
                    images: Vec::new(),
                    is_error: true,
                    diff: None,
                },
            ]),
        ];
        let m = messages("sys", &items);
        assert_eq!(m.len(), 5);
        assert_eq!(m[0], json!({"role":"system","content":"sys"}));
        assert_eq!(m[2]["content"], Value::Null);
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a\"}"
        );
        assert_eq!(m[2]["tool_calls"][1]["function"]["arguments"], "{}");
        assert_eq!(
            m[4],
            json!({"role":"tool","tool_call_id":"c2","content":"bad input"})
        );
    }

    #[test]
    fn litellm_anthropic_usage_splits_cache_creation_and_reads_cost() {
        let stream = sse(&[
            json!({"choices":[{"index":0,"delta":{"content":"ok"}}]}),
            json!({"choices":[], "usage":{
                "prompt_tokens": 2006,
                "completion_tokens": 300,
                "prompt_tokens_details": {
                    "cached_tokens": 1500,
                    "cache_creation_tokens": 400
                },
                "cache_creation_input_tokens": 400,
                "cache_read_input_tokens": 1500,
                "cost": 0.01234
            }}),
        ]);
        let reply = read_stream(
            sse::Reader::new(stream.as_bytes()),
            &mut Collect(String::new()),
        )
        .unwrap();
        assert_eq!(reply.usage.input, 106);
        assert_eq!(reply.usage.cache_read, 1500);
        assert_eq!(reply.usage.cache_write, 400);
        assert_eq!(reply.usage.output, 300);
        assert_eq!(reply.cost, Some(0.01234));
    }

    #[test]
    fn litellm_body_chooses_caching_by_model_family() {
        let items = [Item::User("hello".into())];
        let tools = [ToolDef {
            name: "read".into(),
            description: "d".into(),
            schema: json!({"type":"object"}),
        }];
        let conv = Conversation {
            system: "sys",
            tools: &tools,
            items: &items,
            session: "sess-12345678",
        };
        let litellm_cfg = |model: &str, retention: CacheRetention| ProviderConfig {
            model: model.into(),
            cache_affinity: true,
            cache_retention: retention,
            litellm: Some(LitellmConfig::default()),
            ..config("https://proxy.example.com/v1")
        };

        let claude = body_for(
            &litellm_cfg("claude-sonnet-5", CacheRetention::Long),
            None,
            &conv,
        );
        assert!(claude.get("prompt_cache_key").is_none());
        assert_eq!(
            claude["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            claude["tools"][0]["function"]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            claude["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );

        let aliased = body_for(
            &litellm_cfg("corp-fast", CacheRetention::Short),
            Some("bedrock/us.anthropic.claude-sonnet-5"),
            &conv,
        );
        assert_eq!(
            aliased["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );

        let openai_cfg = ProviderConfig {
            litellm: Some(LitellmConfig {
                safety_identifier: Some("hash-123".into()),
                ..LitellmConfig::default()
            }),
            ..litellm_cfg("gpt-5.6", CacheRetention::Long)
        };
        let openai_model = body_for(&openai_cfg, None, &conv);
        assert_eq!(openai_model["prompt_cache_key"], "sess-12345678");
        assert_eq!(openai_model["prompt_cache_retention"], "24h");
        assert_eq!(openai_model["safety_identifier"], "hash-123");
        assert_eq!(openai_model["messages"][0]["content"], "sys");

        let claude_with_safety = ProviderConfig {
            litellm: Some(LitellmConfig {
                safety_identifier: Some("hash-123".into()),
                ..LitellmConfig::default()
            }),
            ..litellm_cfg("claude-sonnet-5", CacheRetention::Short)
        };
        assert!(
            body_for(&claude_with_safety, None, &conv)
                .get("safety_identifier")
                .is_none()
        );

        let aliased_openai = body_for(
            &ProviderConfig {
                litellm: Some(LitellmConfig {
                    safety_identifier: Some("hash-123".into()),
                    ..LitellmConfig::default()
                }),
                ..litellm_cfg("corp-gpt", CacheRetention::Short)
            },
            Some("openai/gpt-5.4"),
            &conv,
        );
        assert_eq!(aliased_openai["safety_identifier"], "hash-123");

        let gemini = body_for(
            &litellm_cfg("gemini-2.5-pro", CacheRetention::Short),
            None,
            &conv,
        );
        assert!(gemini.get("prompt_cache_key").is_none());
        assert_eq!(gemini["messages"][0]["content"], "sys");
    }
}
