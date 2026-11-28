use super::Model;

use crate::{function::ToolResult, multiline_text, utils::dimmed_text};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Text(String::new()),
        }
    }
}

impl Message {
    pub fn new(role: MessageRole, content: MessageContent) -> Self {
        Self { role, content }
    }

    pub fn merge_system(&mut self, system: MessageContent) {
        match (&mut self.content, system) {
            (MessageContent::Text(text), MessageContent::Text(system_text)) => {
                self.content = MessageContent::Array(vec![
                    MessageContentPart::Text { text: system_text },
                    MessageContentPart::Text {
                        text: text.to_string(),
                    },
                ])
            }
            (MessageContent::Array(list), MessageContent::Text(system_text)) => {
                list.insert(0, MessageContentPart::Text { text: system_text })
            }
            (MessageContent::Text(text), MessageContent::Array(mut system_list)) => {
                system_list.push(MessageContentPart::Text {
                    text: text.to_string(),
                });
                self.content = MessageContent::Array(system_list);
            }
            (MessageContent::Array(list), MessageContent::Array(mut system_list)) => {
                system_list.append(list);
                self.content = MessageContent::Array(system_list);
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    Assistant,
    User,
    Tool,
}

#[allow(dead_code)]
impl MessageRole {
    pub fn is_system(&self) -> bool {
        matches!(self, MessageRole::System)
    }

    pub fn is_user(&self) -> bool {
        matches!(self, MessageRole::User)
    }

    pub fn is_assistant(&self) -> bool {
        matches!(self, MessageRole::Assistant)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Array(Vec<MessageContentPart>),
    // Note: This type is primarily for convenience and does not exist in OpenAI's API.
    ToolCalls(MessageContentToolCalls),
}

impl MessageContent {
    pub fn render_input(
        &self,
        resolve_url_fn: impl Fn(&str) -> String,
        agent_info: &Option<(String, Vec<String>)>,
    ) -> String {
        match self {
            MessageContent::Text(text) => multiline_text(text),
            MessageContent::Array(list) => {
                let (mut concated_text, mut files) = (String::new(), vec![]);
                for item in list {
                    match item {
                        MessageContentPart::Text { text } => {
                            concated_text = format!("{concated_text} {text}")
                        }
                        MessageContentPart::ImageUrl { image_url } => {
                            files.push(resolve_url_fn(&image_url.url))
                        }
                    }
                }
                if !concated_text.is_empty() {
                    concated_text = format!(" -- {}", multiline_text(&concated_text))
                }
                format!(".file {}{}", files.join(" "), concated_text)
            }
            MessageContent::ToolCalls(MessageContentToolCalls {
                tool_results, text, ..
            }) => {
                let mut lines = vec![];
                if !text.is_empty() {
                    lines.push(text.clone())
                }
                for tool_result in tool_results {
                    let mut parts = vec!["Call".to_string()];
                    if let Some((agent_name, functions)) = agent_info {
                        if functions.contains(&tool_result.call.name) {
                            parts.push(agent_name.clone())
                        }
                    }
                    parts.push(tool_result.call.name.clone());
                    parts.push(tool_result.call.arguments.to_string());
                    lines.push(dimmed_text(&parts.join(" ")));
                }
                lines.join("\n")
            }
        }
    }

    pub fn merge_prompt(&mut self, replace_fn: impl Fn(&str) -> String) {
        match self {
            MessageContent::Text(text) => *text = replace_fn(text),
            MessageContent::Array(list) => {
                if list.is_empty() {
                    list.push(MessageContentPart::Text {
                        text: replace_fn(""),
                    })
                } else if let Some(MessageContentPart::Text { text }) = list.get_mut(0) {
                    *text = replace_fn(text)
                }
            }
            MessageContent::ToolCalls(_) => {}
        }
    }

    pub fn to_text(&self) -> String {
        match self {
            MessageContent::Text(text) => text.to_string(),
            MessageContent::Array(list) => {
                let mut parts = vec![];
                for item in list {
                    if let MessageContentPart::Text { text } = item {
                        parts.push(text.clone())
                    }
                }
                parts.join("\n\n")
            }
            MessageContent::ToolCalls(_) => String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageContentToolCalls {
    pub tool_results: Vec<ToolResult>,
    pub text: String,
    pub sequence: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rounds: Vec<usize>,
}

impl MessageContentToolCalls {
    pub fn new(tool_results: Vec<ToolResult>, text: String) -> Self {
        Self {
            tool_results,
            text,
            sequence: false,
            rounds: vec![],
        }
    }

    pub fn merge(&mut self, tool_results: Vec<ToolResult>, _text: String) {
        if self.rounds.is_empty() && !self.tool_results.is_empty() {
            self.rounds.push(self.tool_results.len());
        }
        if !tool_results.is_empty() {
            self.rounds.push(tool_results.len());
        }
        self.tool_results.extend(tool_results);
        self.text.clear();
        self.sequence = true;
    }

    /// Split `tool_results` back into per-round batches.
    /// Preserves parallel calls within each round even after multi-round `merge()` calls,
    /// while remaining backward-compatible with legacy serialized sessions that lack `rounds`.
    pub fn grouped_tool_results(&self) -> Vec<&[ToolResult]> {
        if self.tool_results.is_empty() {
            return vec![];
        }
        if !self.rounds.is_empty()
            && self.rounds.iter().all(|&n| n > 0)
            && self.rounds.iter().sum::<usize>() == self.tool_results.len()
        {
            let mut groups = Vec::with_capacity(self.rounds.len());
            let mut offset = 0;
            for &count in &self.rounds {
                groups.push(&self.tool_results[offset..offset + count]);
                offset += count;
            }
            return groups;
        }
        if !self.sequence {
            vec![self.tool_results.as_slice()]
        } else {
            self.tool_results.chunks(1).collect()
        }
    }
}

pub fn patch_messages(messages: &mut Vec<Message>, model: &Model) {
    if messages.is_empty() {
        return;
    }
    if let Some(prefix) = model.system_prompt_prefix() {
        if messages[0].role.is_system() {
            messages[0].merge_system(MessageContent::Text(prefix.to_string()));
        } else {
            messages.insert(
                0,
                Message {
                    role: MessageRole::System,
                    content: MessageContent::Text(prefix.to_string()),
                },
            );
        }
    }
    if model.no_system_message() && messages[0].role.is_system() {
        let system_message = messages.remove(0);
        if let (Some(message), system) = (messages.get_mut(0), system_message.content) {
            message.merge_system(system);
        }
    }
}

pub fn extract_system_message(messages: &mut Vec<Message>) -> Option<String> {
    if messages[0].role.is_system() {
        let system_message = messages.remove(0);
        return Some(system_message.content.to_text());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::ToolCall;
    use serde_json::json;

    fn make_tr(name: &str, sig: Option<&str>) -> ToolResult {
        let call = ToolCall::new(name.into(), json!({}), Some(format!("id_{name}")))
            .with_thought_signature(sig.map(|s| s.to_string()));
        ToolResult::new(call, json!({"ok": true}))
    }

    #[test]
    fn test_grouped_tool_results_parallel_and_multi_round() {
        // Round 1: two parallel calls (only first has thought_signature)
        let mut tc = MessageContentToolCalls::new(
            vec![make_tr("a", Some("sig1")), make_tr("b", None)],
            String::new(),
        );
        let r1 = tc.grouped_tool_results();
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].len(), 2);

        // Round 2: one sequential call
        tc.merge(vec![make_tr("c", Some("sig2"))], String::new());
        let r2 = tc.grouped_tool_results();
        assert_eq!(r2.len(), 2);
        assert_eq!(r2[0].len(), 2);
        assert_eq!(r2[0][0].call.name, "a");
        assert_eq!(r2[0][1].call.name, "b");
        assert_eq!(r2[1].len(), 1);
        assert_eq!(r2[1][0].call.name, "c");

        // Legacy deserialization without `rounds` field still falls back to 1-per-round when sequence=true
        let legacy: MessageContentToolCalls = serde_json::from_value(json!({
            "tool_results": [make_tr("x", None), make_tr("y", None)],
            "text": "",
            "sequence": true
        }))
        .unwrap();
        assert!(legacy.rounds.is_empty());
        let groups = legacy.grouped_tool_results();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[1].len(), 1);
    }
}
