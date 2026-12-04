use serde_json::{Value, json};

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub id: u64,
    pub result: Result<Value, String>,
}

pub fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

pub fn notification(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

pub fn reply(text: &str) -> Option<Reply> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    let id = value.get("id")?.as_u64()?;
    Some(reply_value(id, &mut value))
}

fn reply_value(id: u64, value: &mut Value) -> Reply {
    let result = match value.get("error") {
        Some(error) => Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the server said nothing about it")
            .to_owned()),
        None => value
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| "a reply with neither a result nor an error".to_owned()),
    };
    Reply { id, result }
}

pub(super) const PROTOCOL: &str = "2025-06-18";

pub(super) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL,
        "capabilities": {},
        "clientInfo": {"name": "saddle", "version": env!("CARGO_PKG_VERSION")},
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

pub(super) fn listed_tools(
    mut result: Value,
    default_schema: impl Fn() -> Value,
) -> impl Iterator<Item = Tool> {
    let tools = match result.get_mut("tools").map(Value::take) {
        Some(Value::Array(tools)) => tools,
        _ => Vec::new(),
    };
    tools.into_iter().filter_map(move |mut tool| {
        let name = tool.get("name")?.as_str()?.to_owned();
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let schema = tool
            .get_mut("inputSchema")
            .map_or_else(&default_schema, Value::take);
        Some(Tool {
            name,
            description,
            schema,
        })
    })
}

pub(super) fn call_result(result: &Value) -> (bool, String) {
    let failed = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut out = String::new();
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        return (failed, out);
    };
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        match block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
        {
            "text" => out.push_str(
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            "image" => {
                out.push_str("[an image, ");
                out.push_str(
                    block
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown type"),
                );
                out.push(']');
            }
            "resource_link" => {
                out.push_str("[a link to ");
                out.push_str(
                    block
                        .get("uri")
                        .and_then(Value::as_str)
                        .unwrap_or("an unnamed resource"),
                );
                out.push(']');
            }
            other => {
                out.push('[');
                out.push_str(other);
                out.push(']');
            }
        }
    }
    (failed, out)
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Reply(Reply),
    Request {
        id: u64,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
    },
}

pub fn message(text: &str) -> Option<Message> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    let method = value.get("method").and_then(Value::as_str);
    let id = value.get("id").and_then(Value::as_u64);
    Some(match (method, id) {
        (Some(method), Some(id)) => Message::Request {
            id,
            method: method.to_owned(),
            params: value.get_mut("params").map_or(Value::Null, Value::take),
        },
        (Some(method), None) => Message::Notification {
            method: method.to_owned(),
        },
        (None, id) => Message::Reply(reply_value(id?, &mut value)),
    })
}

pub fn response(id: u64, result: Result<Value, String>) -> String {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
        Err(message) => json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": message}})
        .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_and_a_notification_differ_only_by_their_id() {
        assert_eq!(
            request(7, "tools/list", json!({})),
            r#"{"id":7,"jsonrpc":"2.0","method":"tools/list","params":{}}"#
        );
        assert_eq!(
            notification("notifications/initialized", json!({})),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#
        );
    }

    #[test]
    fn a_reply_is_matched_by_its_id_and_an_error_is_a_failure_not_a_host_error() {
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[]}}"#),
            Some(Reply {
                id: 3,
                result: Ok(json!({"tools": []}))
            })
        );
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32601,"message":"no such method"}}"#),
            Some(Reply {
                id: 4,
                result: Err("no such method".to_owned())
            })
        );
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#),
            None
        );
        assert_eq!(reply("not json at all"), None);
    }

    #[test]
    fn classification_preserves_null_and_error_precedence() {
        let reply_with_null = r#"{"id":4,"result":null}"#;
        assert_eq!(
            message(reply_with_null),
            Some(Message::Reply(Reply {
                id: 4,
                result: Ok(Value::Null)
            }))
        );
        let error_with_result = r#"{"id":4,"error":null,"result":42}"#;
        assert_eq!(
            message(error_with_result),
            Some(Message::Reply(Reply {
                id: 4,
                result: Err("the server said nothing about it".into()),
            }))
        );
        let request_with_result = r#"{"id":5,"method":"roots/list","result":42}"#;
        assert_eq!(
            message(request_with_result),
            Some(Message::Request {
                id: 5,
                method: "roots/list".into(),
                params: Value::Null
            })
        );
        assert_eq!(reply(request_with_result).unwrap().result, Ok(json!(42)));
    }

    #[test]
    fn catalogue_preserves_order_and_explicit_null_schema_with_either_fallback() {
        let page = json!({"tools": [
            {"name": "first", "description": "described"},
            {"name": 3},
            {"name": "second", "description": false, "inputSchema": null},
            {"name": "third", "inputSchema": {"required": ["path"]}}
        ]});
        for fallback in [json!({}), json!({"type":"object"})] {
            let tools: Vec<_> = listed_tools(page.clone(), || fallback.clone()).collect();
            assert_eq!(
                tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                ["first", "second", "third"]
            );
            assert_eq!(tools[0].description, "described");
            assert_eq!(tools[0].schema, fallback);
            assert_eq!(tools[1].description, "");
            assert_eq!(tools[1].schema, Value::Null);
            assert_eq!(tools[2].schema, json!({"required": ["path"]}));
        }
        assert_eq!(listed_tools(json!({"tools":{}}), || json!({})).count(), 0);
    }

    #[test]
    fn call_result_keeps_blank_lines_and_replaces_non_text_with_placeholders() {
        let (failed, text) = call_result(&json!({"isError": true, "content": [
            {"type":"text", "text":"hello"}, {"type":"text"},
            {"type":"image", "mimeType":"image/png", "data":"not included"},
            {"type":"resource_link", "uri":"a"}, {}, {"type":"text", "text":""}
        ]}));
        assert!(failed);
        assert_eq!(
            text,
            "hello\n\n[an image, image/png]\n[a link to a]\n[unknown]\n"
        );
        assert_eq!(
            call_result(&json!({"isError": "yes", "content": {}})),
            (false, String::new())
        );
    }
}
