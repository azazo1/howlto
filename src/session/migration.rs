//! 将旧版会话消息迁移到当前 rig 格式.

use std::collections::HashMap;

use rig_core::message::CallId;
use serde_json::{Value, json};

use crate::error::{Error, Result};

use super::Session;

pub(super) const CURRENT_VERSION: u64 = 2;

pub(super) fn decode(content: &str) -> Result<Session> {
    let mut value: Value = serde_json::from_str(content)?;
    let version = match value.get("version") {
        None => 1,
        Some(version) => version
            .as_u64()
            .ok_or_else(|| invalid("会话版本必须是整数"))?,
    };
    match version {
        1 => migrate_messages(&mut value)?,
        CURRENT_VERSION => {}
        _ => return Err(invalid(format!("不支持会话版本 {version}"))),
    }
    value["version"] = json!(CURRENT_VERSION);
    serde_json::from_value(value).map_err(|error| invalid(format!("无法读取会话消息: {error}")))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidInput(message.into())
}

fn migrate_messages(session: &mut Value) -> Result<()> {
    let messages = session
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid("旧会话缺少消息列表"))?;
    let mut calls: HashMap<String, (Value, Value)> = HashMap::new();
    for message in messages {
        let assistant = message["role"] == "assistant";
        let user = message["role"] == "user";
        if !assistant && !user {
            continue;
        }
        let parts = message
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| invalid("旧会话消息缺少内容列表"))?;
        for part in parts {
            if assistant {
                if part.get("function").is_some() {
                    let old_id = part["id"].as_str().unwrap_or_default().to_owned();
                    let call_id = part["call_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .unwrap_or(&old_id)
                        .to_owned();
                    let id = serde_json::to_value(CallId::from_wire(call_id.clone()))?;
                    let name = part["function"]["name"].clone();
                    calls.insert(old_id, (id.clone(), name.clone()));
                    calls.insert(call_id, (id.clone(), name));
                    part["type"] = json!("toolcall");
                    part["id"] = id;
                } else if part.get("text").is_some() {
                    part["type"] = json!("text");
                } else if let Some(reasoning) = part.get("content").and_then(Value::as_array) {
                    if reasoning.iter().any(|item| {
                        !matches!(item["type"].as_str(), Some("text" | "summary"))
                            || !item["content"]["signature"].is_null()
                    }) {
                        return Err(invalid("旧会话包含无法自动迁移的加密或签名推理内容"));
                    }
                    let text = reasoning
                        .iter()
                        .filter_map(|item| match item["type"].as_str() {
                            Some("text") => item["content"]["text"].as_str(),
                            Some("summary") => item["content"].as_str(),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    *part = json!({"type": "reasoning", "text": text});
                } else if part.get("data").is_some() {
                    part["type"] = json!("image");
                } else {
                    return Err(invalid("旧会话包含无法识别的 assistant 内容"));
                }
            } else if part["type"] == "toolresult" {
                let call = part["call_id"]
                    .as_str()
                    .and_then(|id| calls.get(id))
                    .or_else(|| part["id"].as_str().and_then(|id| calls.get(id)))
                    .ok_or_else(|| invalid("旧会话的工具结果缺少对应调用"))?;
                part["call"] = call.0.clone();
                part["name"] = call.1.clone();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rig_core::message::{AssistantContent, Message, UserContent};

    use super::*;

    fn legacy_session() -> Value {
        json!({
            "id": "00000000-0000-4000-8000-000000000001",
            "created_at": 1, "updated_at": 2, "cwd": "/tmp/project",
            "last_prompt": "question", "final_text": "answer", "commands": [],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "question"}]},
                {"role": "assistant", "id": "response_1", "content": [
                    {"id": null, "content": [{"type": "text", "content": {"text": "reason"}}]},
                    {"text": "checking"},
                    {"id": "item_1", "call_id": "call_1", "function": {
                        "name": "explore", "arguments": {"command": "pwd"}
                    }}
                ]},
                {"role": "user", "content": [{"type": "toolresult", "id": "item_1",
                    "call_id": "call_1", "content": [{"type": "text", "text": "/tmp/project"}]}]},
                {"role": "assistant", "id": null, "content": [{"text": "answer"}]}
            ]
        })
    }

    #[test]
    fn legacy_history_preserves_text_and_tool_pairs() {
        let session = decode(&legacy_session().to_string()).unwrap();
        assert_eq!(session.version, CURRENT_VERSION);
        assert_eq!(session.messages.len(), 4);
        let Message::Assistant(assistant) = &session.messages[1] else {
            panic!()
        };
        assert!(
            matches!(&assistant.content[0], AssistantContent::Reasoning(reasoning) if reasoning.text == "reason")
        );
        assert_eq!(assistant.content[1].as_text(), Some("checking"));
        let call = assistant.content[2].as_tool_call().unwrap();
        let Message::User { content } = &session.messages[2] else {
            panic!()
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!()
        };
        assert_eq!(call.id.wire(), "call_1");
        assert_eq!(result.call, call.id);
        assert_eq!(result.name, call.function.name);
        assert_eq!(result.content[0].as_text(), Some("/tmp/project"));
        let reloaded = decode(&serde_json::to_string(&session).unwrap()).unwrap();
        assert_eq!(reloaded.messages, session.messages);
    }

    #[test]
    fn future_versions_and_unpaired_results_are_rejected() {
        let mut value = legacy_session();
        value["version"] = json!(CURRENT_VERSION + 1);
        assert!(decode(&value.to_string()).is_err());
        value.as_object_mut().unwrap().remove("version");
        value["messages"].as_array_mut().unwrap().remove(1);
        assert!(decode(&value.to_string()).is_err());
        let mut encrypted = legacy_session();
        encrypted["messages"][1]["content"][0]["content"] =
            json!([{"type": "encrypted", "content": "opaque"}]);
        assert!(decode(&encrypted.to_string()).is_err());
    }
}
