use super::*;

use crate::utils::strip_think_tag;

use anyhow::{Context, Result};
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::{json, Value};

const API_BASE: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OpenAIConfig {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    pub organization_id: Option<String>,
    pub api_key_command: Option<String>,
    pub api_key_command_expires_in: Option<u64>,
    #[serde(default)]
    pub models: Vec<ModelData>,
    pub patch: Option<RequestPatch>,
    pub extra: Option<ExtraConfig>,
}

impl OpenAIClient {
    config_get_fn!(api_key, get_api_key);
    config_get_fn!(api_base, get_api_base);

    pub const PROMPTS: [PromptAction<'static>; 1] = [("api_key", "API Key", None)];
}

impl_client_trait!(
    OpenAIClient,
    (
        prepare_chat_completions,
        openai_chat_completions,
        openai_chat_completions_streaming
    ),
    (prepare_embeddings, openai_embeddings),
    (noop_prepare_rerank, noop_rerank),
);

fn prepare_chat_completions(
    self_: &OpenAIClient,
    data: ChatCompletionsData,
) -> Result<RequestData> {
    let api_key = resolve_api_key(self_.name(), self_.get_api_key(), self_.config.api_key_command.as_deref(), self_.config.api_key_command_expires_in)?;
    let api_base = self_
        .get_api_base()
        .unwrap_or_else(|_| API_BASE.to_string());

    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));

    let body = openai_build_chat_completions_body(data, &self_.model);

    let mut request_data = RequestData::new(url, body);

    request_data.bearer_auth(api_key);
    if let Some(organization_id) = &self_.config.organization_id {
        request_data.header("OpenAI-Organization", organization_id);
    }

    Ok(request_data)
}

fn prepare_embeddings(self_: &OpenAIClient, data: &EmbeddingsData) -> Result<RequestData> {
    let api_key = resolve_api_key(self_.name(), self_.get_api_key(), self_.config.api_key_command.as_deref(), self_.config.api_key_command_expires_in)?;
    let api_base = self_
        .get_api_base()
        .unwrap_or_else(|_| API_BASE.to_string());

    let url = format!("{api_base}/embeddings");

    let body = openai_build_embeddings_body(data, &self_.model);

    let mut request_data = RequestData::new(url, body);

    request_data.bearer_auth(api_key);
    if let Some(organization_id) = &self_.config.organization_id {
        request_data.header("OpenAI-Organization", organization_id);
    }

    Ok(request_data)
}

pub async fn openai_chat_completions(
    builder: RequestBuilder,
    _model: &Model,
) -> Result<ChatCompletionsOutput> {
    let res = builder.send().await?;
    let status = res.status();
    let data: Value = response_to_json(res).await?;
    if !status.is_success() {
        catch_error(&data, status.as_u16())?;
    }

    debug!("non-stream-data: {data}");
    openai_extract_chat_completions(&data)
}

#[derive(Default)]
struct PendingToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
    extra_content: Option<Value>,
}

#[derive(Default)]
struct OpenAiStreamState {
    pending_tool_calls: Vec<PendingToolCall>,
    reasoning_state: u8,
}

impl OpenAiStreamState {
    fn flush_tool_calls(&mut self, handler: &mut SseHandler) -> Result<()> {
        for mut call in self.pending_tool_calls.drain(..) {
            if call.name.is_empty() {
                continue;
            }
            if call.arguments.is_empty() {
                call.arguments = String::from("{}");
            }
            let arguments: Value = call.arguments.parse().with_context(|| {
                format!(
                    "Tool call '{}' have non-JSON arguments '{}'",
                    call.name, call.arguments
                )
            })?;
            handler.tool_call(
                ToolCall::new(call.name, arguments, normalize_function_id(&call.id))
                    .with_extra_content(call.extra_content),
            )?;
        }
        Ok(())
    }

    fn handle_message(&mut self, message: SseMmessage, handler: &mut SseHandler) -> Result<bool> {
        if message.data == "[DONE]" {
            self.flush_tool_calls(handler)?;
            return Ok(true);
        }
        let data: Value = serde_json::from_str(&message.data)?;
        debug!("stream-data: {data}");
        if let Some(text) = extract_message_content_text(&data["choices"][0]["delta"]["content"])
            .filter(|v| !v.is_empty())
        {
            if self.reasoning_state == 1 {
                handler.text("\n</think>\n\n")?;
                self.reasoning_state = 0;
            }
            handler.text(&text)?;
        } else if let Some(text) = data["choices"][0]["delta"]["reasoning_content"]
            .as_str()
            .or_else(|| data["choices"][0]["delta"]["reasoning"].as_str())
            .filter(|v| !v.is_empty())
        {
            if self.reasoning_state == 0 {
                handler.text("<think>\n")?;
                self.reasoning_state = 1;
            }
            handler.text(text)?;
        }
        if let Some(tool_calls) = data["choices"][0]["delta"]["tool_calls"].as_array() {
            if !tool_calls.is_empty() {
                if self.reasoning_state == 1 {
                    handler.text("\n</think>\n\n")?;
                    self.reasoning_state = 0;
                }
                for tc in tool_calls {
                    let index = tc["index"].as_u64();
                    let id = tc["id"].as_str().filter(|v| !v.is_empty());
                    let function = tc["function"].as_object();
                    let extra = tc.get("extra_content").filter(|v| !v.is_null());

                    let slot_idx = if let Some(new_id) = id {
                        if let Some(pos) =
                            self.pending_tool_calls.iter().position(|c| c.id == new_id)
                        {
                            pos
                        } else if let Some(idx) = index {
                            if let Some(pos) = self
                                .pending_tool_calls
                                .iter()
                                .position(|c| c.index == Some(idx) && c.id.is_empty())
                            {
                                pos
                            } else {
                                self.pending_tool_calls.push(PendingToolCall {
                                    index: Some(idx),
                                    ..Default::default()
                                });
                                self.pending_tool_calls.len() - 1
                            }
                        } else {
                            self.pending_tool_calls.push(PendingToolCall::default());
                            self.pending_tool_calls.len() - 1
                        }
                    } else if let Some(idx) = index {
                        if let Some(pos) = self
                            .pending_tool_calls
                            .iter()
                            .rposition(|c| c.index == Some(idx))
                        {
                            pos
                        } else {
                            self.pending_tool_calls.push(PendingToolCall {
                                index: Some(idx),
                                ..Default::default()
                            });
                            self.pending_tool_calls.len() - 1
                        }
                    } else {
                        if self.pending_tool_calls.is_empty() {
                            self.pending_tool_calls.push(PendingToolCall::default());
                        }
                        self.pending_tool_calls.len() - 1
                    };

                    let slot = &mut self.pending_tool_calls[slot_idx];
                    if slot.index.is_none() {
                        slot.index = index;
                    }
                    if let Some(new_id) = id {
                        slot.id = new_id.to_string();
                    }
                    if let Some(function) = function {
                        if let Some(name) = function.get("name").and_then(|v| v.as_str()) {
                            if name.starts_with(&slot.name) {
                                slot.name = name.to_string();
                            } else {
                                slot.name.push_str(name);
                            }
                        }
                        if let Some(arguments) = function.get("arguments").and_then(|v| v.as_str())
                        {
                            slot.arguments.push_str(arguments);
                        }
                    }
                    if let Some(extra) = extra {
                        slot.extra_content = Some(extra.clone());
                    }
                }
            }
        }
        Ok(false)
    }

    fn finish(&mut self, handler: &mut SseHandler) -> Result<()> {
        self.flush_tool_calls(handler)
    }
}

pub async fn openai_chat_completions_streaming(
    builder: RequestBuilder,
    handler: &mut SseHandler,
    _model: &Model,
) -> Result<()> {
    let mut state = OpenAiStreamState::default();
    let handle = |message: SseMmessage| -> Result<bool> { state.handle_message(message, handler) };

    sse_stream(builder, handle).await?;
    state.finish(handler)
}

pub async fn openai_embeddings(
    builder: RequestBuilder,
    _model: &Model,
) -> Result<EmbeddingsOutput> {
    let res = builder.send().await?;
    let status = res.status();
    let data: Value = response_to_json(res).await?;
    if !status.is_success() {
        catch_error(&data, status.as_u16())?;
    }
    let res_body: EmbeddingsResBody =
        serde_json::from_value(data).context("Invalid embeddings data")?;
    let output = res_body.data.into_iter().map(|v| v.embedding).collect();
    Ok(output)
}

#[derive(Deserialize)]
struct EmbeddingsResBody {
    data: Vec<EmbeddingsResBodyEmbedding>,
}

#[derive(Deserialize)]
struct EmbeddingsResBodyEmbedding {
    embedding: Vec<f32>,
}

pub fn openai_build_chat_completions_body(data: ChatCompletionsData, model: &Model) -> Value {
    let ChatCompletionsData {
        messages,
        temperature,
        top_p,
        functions,
        stream,
        cache_content_blocks: _,
        cache_warm: _,
    } = data;

    let messages_len = messages.len();
    let messages: Vec<Value> = messages
        .into_iter()
        .enumerate()
        .flat_map(|(i, message)| {
            let Message { role, content } = message;
            match content {
                MessageContent::ToolCalls(tool_calls) => {
                    let mut round_messages = Vec::new();
                    for round in tool_calls.grouped_tool_results() {
                        let assistant_tool_calls: Vec<_> = round
                            .iter()
                            .map(|tool_result| {
                                let mut tc = json!({
                                    "id": tool_result.call.id,
                                    "type": "function",
                                    "function": {
                                        "name": tool_result.call.name,
                                        "arguments": tool_result.call.arguments.to_string(),
                                    },
                                });
                                if let Some(extra) = tool_result
                                    .call
                                    .extra_content
                                    .as_ref()
                                    .filter(|v| !v.is_null())
                                {
                                    tc["extra_content"] = extra.clone();
                                }
                                tc
                            })
                            .collect();
                        round_messages.push(json!({
                            "role": MessageRole::Assistant,
                            "tool_calls": assistant_tool_calls,
                        }));
                        for tool_result in round {
                            round_messages.push(json!({
                                "role": "tool",
                                "content": tool_result.output.to_string(),
                                "tool_call_id": tool_result.call.id,
                            }));
                        }
                    }
                    round_messages
                }
                MessageContent::Text(text) if role.is_assistant() && i != messages_len - 1 => {
                    vec![json!({ "role": role, "content": strip_think_tag(&text) }
                    )]
                }
                _ => vec![json!({ "role": role, "content": content })],
            }
        })
        .collect();

    let mut body = json!({
        "model": &model.real_name(),
        "messages": messages,
    });

    if let Some(v) = model.max_tokens_param() {
        if model
            .patch()
            .and_then(|v| v.get("body").and_then(|v| v.get("max_tokens")))
            == Some(&Value::Null)
        {
            body["max_completion_tokens"] = v.into();
        } else {
            body["max_tokens"] = v.into();
        }
    }
    if let Some(v) = temperature {
        body["temperature"] = v.into();
    }
    if let Some(v) = top_p {
        body["top_p"] = v.into();
    }
    if stream {
        body["stream"] = true.into();
    }
    if let Some(functions) = functions {
        body["tools"] = functions
            .iter()
            .map(|v| {
                json!({
                    "type": "function",
                    "function": v,
                })
            })
            .collect();
    }

    // Smart prompt caching for Claude models served via OpenAI-compatible providers.
    // Enables prompt caching on providers like OpenRouter that pass through
    // Anthropic's cache_control annotations in the OpenAI message format.
    let model_name_lower = model.name().to_lowercase();
    let real_name_lower = model.real_name().to_lowercase();
    if model_name_lower.contains("claude") || real_name_lower.contains("claude") {
        let has_multi_messages = body["messages"].as_array().map_or(false, |m| m.len() > 1);
        let has_tools = body.get("tools").is_some();
        let should_cache = has_multi_messages || has_tools;

        if should_cache {
            // Add cache_control to last tool for tool-level caching
            if let Some(tools_arr) = body.get_mut("tools").and_then(|t| t.as_array_mut()) {
                if let Some(last_tool) = tools_arr.last_mut() {
                    last_tool["cache_control"] = json!({"type": "ephemeral"});
                }
            }
            if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
                // Add cache_control to system message if present
                if let Some(system_msg) = messages.iter_mut().find(|m| m["role"] == "system") {
                    if let Some(content_str) = system_msg["content"].as_str().map(|s| s.to_string()) {
                        system_msg["content"] = json!([{
                            "type": "text",
                            "text": content_str,
                            "cache_control": {"type": "ephemeral"}
                        }]);
                    }
                }
                // Add cache_control to last message for multi-turn caching
                let len = messages.len();
                if len > 1 {
                    let last_idx = len - 1;
                    if let Some(content_str) = messages[last_idx]["content"].as_str().map(|s| s.to_string()) {
                        messages[last_idx]["content"] = json!([{
                            "type": "text",
                            "text": content_str,
                            "cache_control": {"type": "ephemeral"}
                        }]);
                    } else if messages[last_idx]["content"].is_array() {
                        let content_len = messages[last_idx]["content"].as_array().map_or(0, |a| a.len());
                        if content_len > 0 {
                            messages[last_idx]["content"][content_len - 1]["cache_control"] = json!({"type": "ephemeral"});
                        }
                    }
                }
            }
        }
    }

    body
}

pub fn openai_build_embeddings_body(data: &EmbeddingsData, model: &Model) -> Value {
    json!({
        "input": data.texts,
        "model": model.real_name()
    })
}

/// Extract text from OpenAI/Bifrost `message.content` or `delta.content`,
/// supporting both a plain string and an array of `{"type": "text", "text": "..."}` blocks.
pub fn extract_message_content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(s) = part.as_str() {
                    out.push_str(s);
                } else if let Some(s) = part.get("text").and_then(|v| v.as_str()) {
                    out.push_str(s);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

pub fn openai_extract_chat_completions(data: &Value) -> Result<ChatCompletionsOutput> {
    let text = extract_message_content_text(&data["choices"][0]["message"]["content"])
        .unwrap_or_default();

    let reasoning = data["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .or_else(|| data["choices"][0]["message"]["reasoning"].as_str())
        .unwrap_or_default()
        .trim();

    let mut tool_calls = vec![];
    if let Some(calls) = data["choices"][0]["message"]["tool_calls"].as_array() {
        for call in calls {
            if let (Some(name), Some(arguments), Some(id)) = (
                call["function"]["name"].as_str(),
                call["function"]["arguments"].as_str(),
                call["id"].as_str(),
            ) {
                let arguments: Value = arguments.parse().with_context(|| {
                    format!("Tool call '{name}' have non-JSON arguments '{arguments}'")
                })?;
                tool_calls.push(
                    ToolCall::new(name.to_string(), arguments, Some(id.to_string()))
                        .with_extra_content(
                            call.get("extra_content")
                                .filter(|v| !v.is_null())
                                .cloned(),
                        ),
                );
            }
        }
    };

    if text.is_empty() && tool_calls.is_empty() {
        // Gemini and GPT reasoning models intermittently return null content
        // when the reasoning budget is exhausted or the proxy returns a
        // degraded response. Warn and return empty output rather than bailing
        // on a valid 200 response.
        warn!("Received empty content and no tool calls from model (null content response). Full response: {data}");
        return Ok(ChatCompletionsOutput {
            text: String::new(),
            tool_calls: vec![],
            id: data["id"].as_str().map(|v| v.to_string()),
            input_tokens: data["usage"]["prompt_tokens"].as_u64(),
            output_tokens: data["usage"]["completion_tokens"].as_u64(),
            extra: data.get("extra_fields").cloned(),
        });
    }
    let text = if !reasoning.is_empty() {
        format!("<think>\n{reasoning}\n</think>\n\n{text}")
    } else {
        text
    };
    let output = ChatCompletionsOutput {
        text,
        tool_calls,
        id: data["id"].as_str().map(|v| v.to_string()),
        input_tokens: data["usage"]["prompt_tokens"].as_u64(),
        output_tokens: data["usage"]["completion_tokens"].as_u64(),
        extra: data.get("extra_fields").cloned(),
    };
    Ok(output)
}

fn normalize_function_id(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_message_content_text_string_and_array() {
        let s_data = json!({
            "id": "1",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "hello world"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let out_s = openai_extract_chat_completions(&s_data).unwrap();
        assert_eq!(out_s.text, "hello world");

        let arr_data = json!({
            "id": "2",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "part one
"},
                {"type": "text", "text": "part two"}
            ]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let out_arr = openai_extract_chat_completions(&arr_data).unwrap();
        assert_eq!(out_arr.text, "part one
part two");
    }

    #[test]
    fn test_openai_stream_parallel_tool_calls_and_thought_signature() {
        use crate::utils::create_abort_signal;
        use tokio::sync::mpsc::unbounded_channel;

        let (tx, _rx) = unbounded_channel();
        let mut handler = SseHandler::new(tx, create_abort_signal());
        let mut state = OpenAiStreamState::default();

        // Single chunk with 2 parallel calls (Gemini OpenAI-compat pattern)
        let chunk1 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_long_first_id",
                            "type": "function",
                            "function": { "name": "get_weather", "arguments": "{\"city\":\"NY" },
                            "extra_content": { "google": { "thought_signature": "sig_parallel_0" } }
                        },
                        {
                            "index": 1,
                            "id": "call_2",
                            "type": "function",
                            "function": { "name": "get_weather", "arguments": "{\"city\":\"LA\"}" }
                        }
                    ]
                }
            }]
        })
        .to_string();

        // Continuation chunk for index 0 with `"extra_content": null` (must NOT overwrite sig!)
        let chunk2 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "function": { "arguments": "C\"}" },
                            "extra_content": null
                        }
                    ]
                }
            }]
        })
        .to_string();

        state
            .handle_message(SseMmessage { event: String::new(), data: chunk1 }, &mut handler)
            .unwrap();
        state
            .handle_message(SseMmessage { event: String::new(), data: chunk2 }, &mut handler)
            .unwrap();
        // Flush via EOF without [DONE]
        state.finish(&mut handler).unwrap();

        let (_text, calls) = handler.take();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id.as_deref(), Some("call_long_first_id"));
        assert_eq!(calls[0].name, "get_weather");
        assert_eq!(calls[0].arguments, json!({"city": "NYC"}));
        assert_eq!(calls[0].thought_signature(), Some("sig_parallel_0"));
        assert_eq!(calls[1].id.as_deref(), Some("call_2"));
        assert_eq!(calls[1].arguments, json!({"city": "LA"}));
        assert_eq!(calls[1].thought_signature(), None);
    }

    #[test]
    fn test_openai_stream_reused_index_shorter_id() {
        use crate::utils::create_abort_signal;
        use tokio::sync::mpsc::unbounded_channel;

        let (tx, _rx) = unbounded_channel();
        let mut handler = SseHandler::new(tx, create_abort_signal());
        let mut state = OpenAiStreamState::default();

        let chunk1 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_very_long_id_0001",
                        "function": { "name": "fn_a", "arguments": "{}" },
                        "extra_content": { "google": { "thought_signature": "sig_a" } }
                    }]
                }
            }]
        })
        .to_string();
        let chunk2 = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "c2",
                        "function": { "name": "fn_b", "arguments": "{}" }
                    }]
                }
            }]
        })
        .to_string();

        state
            .handle_message(SseMmessage { event: String::new(), data: chunk1 }, &mut handler)
            .unwrap();
        state
            .handle_message(SseMmessage { event: String::new(), data: chunk2 }, &mut handler)
            .unwrap();
        state
            .handle_message(SseMmessage { event: String::new(), data: "[DONE]".into() }, &mut handler)
            .unwrap();
        // Calling finish after [DONE] must not duplicate tool calls
        state.finish(&mut handler).unwrap();

        let (_text, calls) = handler.take();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "fn_a");
        assert_eq!(calls[0].thought_signature(), Some("sig_a"));
        assert_eq!(calls[1].name, "fn_b");
        assert_eq!(calls[1].id.as_deref(), Some("c2"));
    }

    #[test]
    fn test_openai_build_body_preserves_parallel_round_with_thought_signature() {
        use crate::function::ToolResult;

        let tr1 = ToolResult::new(
            ToolCall::new("get_weather".into(), json!({"city": "NYC"}), Some("c1".into()))
                .with_thought_signature(Some("sig_r1".into())),
            json!({"temp": 72}),
        );
        let tr2 = ToolResult::new(
            ToolCall::new("get_weather".into(), json!({"city": "LA"}), Some("c2".into())),
            json!({"temp": 75}),
        );
        let tr3 = ToolResult::new(
            ToolCall::new("summarize".into(), json!({}), Some("c3".into()))
                .with_thought_signature(Some("sig_r2".into())),
            json!({"done": true}),
        );
        let mut tc = MessageContentToolCalls::new(vec![tr1, tr2], String::new());
        tc.merge(vec![tr3], String::new());

        let data = ChatCompletionsData {
            messages: vec![
                Message::new(MessageRole::User, MessageContent::Text("hi".into())),
                Message::new(MessageRole::Assistant, MessageContent::ToolCalls(tc)),
            ],
            temperature: None,
            top_p: None,
            functions: None,
            stream: false,
            cache_content_blocks: vec![],
            cache_warm: false,
        };
        let model = Model::new("google", "gemini-4-neon");
        let body = openai_build_chat_completions_body(data, &model);
        let msgs = body["messages"].as_array().unwrap();
        // user + (assistant[c1,c2] + tool c1 + tool c2) + (assistant[c3] + tool c3) = 6
        assert_eq!(msgs.len(), 6);
        assert_eq!(msgs[1]["role"], "assistant");
        let r1_calls = msgs[1]["tool_calls"].as_array().unwrap();
        assert_eq!(r1_calls.len(), 2);
        assert_eq!(r1_calls[0]["extra_content"]["google"]["thought_signature"], "sig_r1");
        assert!(r1_calls[1].get("extra_content").is_none());
        assert_eq!(msgs[4]["role"], "assistant");
        let r2_calls = msgs[4]["tool_calls"].as_array().unwrap();
        assert_eq!(r2_calls.len(), 1);
        assert_eq!(r2_calls[0]["extra_content"]["google"]["thought_signature"], "sig_r2");
    }
}
