//! Claude through the Messages API, by raw HTTP as Rust has no official SDK. Thinking blocks go back unchanged and the
//! conversation is only appended to, as the API checks: `compaction::strip_thinking` is what a compaction does to them.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::http::{self, Url};
use crate::images::{self, ImageLimit};
use crate::llm::{self, Completion, Delta, LlmError, Provider, Request, Usage};
use crate::message::{FunctionCall, Message, ToolCall};

pub const DEFAULT_URL: &str = "https://api.anthropic.com/v1";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_CONTEXT: u64 = 1_000_000;
const API_VERSION: &str = "2026-10-21";
/// A declined request is tried again by the server on a model it picks.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// The models the API documents the `"default"` form of server-side fallbacks for (Haiku 5.5 has none). An id is one of these, or one of these with a date after it.
const FALLBACK_MODELS: [&str; 5] = ["claude-fable-5-1", "claude-mythos-5-1", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5"];

/// Whether the field and the beta header of server-side fallbacks go with this model: for any other the API has no such thing to take.
fn takes_fallbacks(model: &str) -> bool {
    FALLBACK_MODELS.iter().any(|known| model == *known || model.strip_prefix(known).is_some_and(|rest| rest.starts_with('-')))
}
const MAX_TOKENS: u64 = 64000;
const MAX_CONTENT_BLOCKS: u64 = 256;

pub struct Anthropic {
    base: Url,
    key: String,
    max_tokens: u64,
}

fn assistant_blocks(message: &Message) -> Value {
    if let Some(blocks) = &message.provider_blocks {
        return blocks.clone();
    }
    // From another provider, or a summary: its text and calls, without thinking that was not written for this API.
    let mut blocks = Vec::new();
    if let Some(text) = message.content.as_deref().filter(|text| !text.is_empty()) {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for call in message.tool_calls.iter().flatten() {
        // (the API takes an object here and nothing else)
        let input: Value = serde_json::from_str(&call.function.arguments).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
        blocks.push(json!({"type": "tool_use", "id": call.id, "name": call.function.name, "input": input}));
    }
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": "(no answer)"}));
    }
    Value::Array(blocks)
}

/// A message's words and pictures as the API spells them: plain words when there is no picture.
fn user_content(message: &Message, folder: Option<&Path>) -> Value {
    let (pictures, text) = images::loaded(message, folder);
    if pictures.is_empty() {
        return Value::String(text);
    }
    let mut blocks: Vec<Value> = pictures.iter().map(|picture| json!({"type": "image", "source": {"type": "base64", "media_type": picture.media_type, "data": picture.data}})).collect();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    Value::Array(blocks)
}

/// The system prompt and the messages, with no folder for pictures.
pub fn convert(messages: &[Message]) -> (String, Vec<Value>) {
    convert_in(messages, None)
}

/// Merges a `user` content value into an existing `user` message so two consecutive user messages never reach the Messages API.
fn push_user_message(out: &mut Vec<Value>, content: Value) {
    if let Some(last) = out.last_mut().filter(|msg| msg.get("role").and_then(Value::as_str) == Some("user")) {
        let to_blocks = |value: Value| -> Vec<Value> {
            match value {
                Value::Array(items) => items,
                Value::String(text) if text.is_empty() => Vec::new(),
                Value::String(text) => vec![json!({"type": "text", "text": text})],
                other => vec![other],
            }
        };
        let mut combined = to_blocks(last.get("content").cloned().unwrap_or(Value::Null));
        combined.extend(to_blocks(content));
        last["content"] = Value::Array(combined);
        return;
    }
    out.push(json!({"role": "user", "content": content}));
}

/// The system prompt and the messages as the API spells them: a response's tool results go in one user message.
pub fn convert_in(messages: &[Message], folder: Option<&Path>) -> (String, Vec<Value>) {
    let mut system = String::new();
    let mut out: Vec<Value> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    for message in messages {
        if message.role == "tool" {
            let text = message.content.clone().unwrap_or_default();
            let mut block = json!({"type": "tool_result", "tool_use_id": message.tool_call_id, "content": user_content(message, folder)});
            if text.starts_with("error: ") {
                block["is_error"] = json!(true);
            }
            results.push(block);
            continue;
        }
        if !results.is_empty() {
            push_user_message(&mut out, Value::Array(std::mem::take(&mut results)));
        }
        match message.role.as_str() {
            "system" => {
                let text = message.content.as_deref().unwrap_or("");
                if !text.is_empty() {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(text);
                }
            }
            "assistant" => out.push(json!({"role": "assistant", "content": assistant_blocks(message)})),
            _ => push_user_message(&mut out, user_content(message, folder)),
        }
    }
    if !results.is_empty() {
        push_user_message(&mut out, Value::Array(results));
    }
    (system, out)
}

/// `none` and `minimal` are not levels here: thinking cannot be turned off on the current models, only lowered.
pub fn effort_level(effort: Option<&str>) -> &'static str {
    match effort {
        Some("none" | "minimal" | "low") => "low",
        Some("medium") => "medium",
        Some("xhigh") => "xhigh",
        Some("max") => "max",
        _ => "high",
    }
}

pub fn tools_of(schemas: &Value) -> Vec<Value> {
    schemas.as_array().into_iter().flatten().filter_map(|tool| {
        let function = tool.get("function")?;
        Some(json!({
            "name": function.get("name")?,
            "description": function.get("description")?,
            "input_schema": function.get("parameters")?,
            "eager_input_streaming": true,
        }))
    }).collect()
}

pub fn request_body(request: &Request) -> Value {
    request_body_with_limit(request, MAX_TOKENS)
}

fn request_body_with_limit(request: &Request, max_tokens: u64) -> Value {
    let (system, messages) = convert_in(request.messages, request.images);
    let mut body = json!({
        "model": request.model,
        "max_tokens": max_tokens.clamp(1, MAX_TOKENS),
        "stream": true,
        "messages": messages,
        "thinking": {"type": "adaptive", "display": "summarized"},
        "output_config": {"effort": effort_level(request.effort)},
        "cache_control": {"type": "ephemeral"},
    });
    if takes_fallbacks(request.model) {
        body["fallbacks"] = json!("default");
    }
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if let Some(tools) = request.tools {
        body["tools"] = Value::Array(tools_of(tools));
    }
    body
}

fn classify(status: u16, body: &str) -> LlmError {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    classify_error(status, parsed.pointer("/error/type").and_then(Value::as_str).unwrap_or(""), parsed.pointer("/error/message").and_then(Value::as_str).unwrap_or(body))
}

fn classify_error(status: u16, kind: &str, message: &str) -> LlmError {
    if message.contains("prompt is too long") {
        return LlmError::Overflow(llm::with_line(llm::CONTEXT_FULL, message));
    }
    if llm::refuses_images(&message.to_lowercase()) {
        return LlmError::NoVision(llm::with_line(llm::NO_VISION, message));
    }
    if matches!(kind, "rate_limit_error" | "overloaded_error") || status == 429 {
        return LlmError::Transient(llm::with_line(llm::SERVER_BUSY, message));
    }
    // (a web page says nothing of the API's)
    let text = format!("Claude: {}", if message.trim_start().starts_with('<') { "(no details)".to_string() } else { crate::safety::hide_secrets(message) });
    if matches!(kind, "api_error" | "timeout_error") || matches!(status, 408 | 409) || status >= 500 {
        return LlmError::Transient(text);
    }
    // A key the API does not know is a refused key. A key that is good and not allowed something (a model the organisation may not use, a beta it is not in) is the API's own reason, which
    // is what the person has to look at.
    if kind == "authentication_error" || status == 401 {
        return LlmError::Rejected(llm::with_line(llm::KEY_REFUSED, message));
    }
    LlmError::Rejected(text)
}

/// A stream's content blocks by index, assembled, and what to send back.
#[derive(Default)]
struct Assembly {
    blocks: Vec<Map<String, Value>>,
    partial: Vec<String>,
    stop: String,
    prompt: u64,
    cached: Option<u64>,
    completion: u64,
    refused: Option<String>,
}

impl Assembly {
    fn event(&mut self, data: &str, on: &mut dyn FnMut(Delta)) -> Result<(), LlmError> {
        let event: Value = serde_json::from_str(data).map_err(|_| LlmError::Transient(llm::UNREADABLE.to_string()))?;
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(usage) = event.pointer("/message/usage") {
                    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
                    self.prompt = count("input_tokens") + count("cache_read_input_tokens") + count("cache_creation_input_tokens");
                    self.cached = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
                }
            }
            "content_block_start" => {
                let block = event.get("content_block").and_then(Value::as_object).cloned().unwrap_or_default();
                let Some(at_u64) = event.get("index").and_then(Value::as_u64).or(Some(self.blocks.len() as u64)).filter(|idx| *idx < MAX_CONTENT_BLOCKS) else {
                    return Ok(());
                };
                let at = at_u64 as usize;
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(name) = block.get("name").and_then(Value::as_str) {
                        on(Delta::Tool(at, name));
                    }
                }
                while self.blocks.len() <= at {
                    self.blocks.push(Map::new());
                    self.partial.push(String::new());
                }
                self.blocks[at] = block;
            }
            "content_block_delta" => {
                let at = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let (Some(block), Some(delta)) = (self.blocks.get_mut(at), event.get("delta")) else { return Ok(()) };
                let text = |name: &str| delta.get(name).and_then(Value::as_str).unwrap_or("");
                // (in place: a long answer or thinking comes in thousands of pieces, and copying all that had come again for each one cost the
                // square of its length)
                let grow = |block: &mut Map<String, Value>, field: &str, more: &str| match block.get_mut(field) {
                    Some(Value::String(known)) => known.push_str(more),
                    _ => {
                        block.insert(field.to_string(), Value::String(more.to_string()));
                    }
                };
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        grow(block, "text", text("text"));
                        on(Delta::Content(text("text")));
                    }
                    "thinking_delta" => {
                        grow(block, "thinking", text("thinking"));
                        on(Delta::Reasoning(text("thinking")));
                    }
                    "signature_delta" => grow(block, "signature", text("signature")),
                    "input_json_delta" => {
                        self.partial[at].push_str(text("partial_json"));
                        on(Delta::Arguments(at, text("partial_json")));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = reason.to_string();
                }
                if reason_is_refusal(&self.stop) {
                    let category = event.pointer("/delta/stop_details/category").and_then(Value::as_str).unwrap_or("unspecified");
                    self.refused = Some(format!("Claude declined this request ({category})"));
                }
                if let Some(count) = event.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    self.completion = count;
                }
            }
            "error" => {
                let kind = event.pointer("/error/type").and_then(Value::as_str).unwrap_or("");
                let message = event.pointer("/error/message").and_then(Value::as_str).unwrap_or(data);
                return Err(classify_error(0, kind, message));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<Completion, LlmError> {
        if let Some(refused) = self.refused {
            return Err(LlmError::Rejected(refused));
        }
        let mut completion = Completion {
            finish: match self.stop.as_str() {
                "tool_use" => "tool_calls".to_string(),
                "max_tokens" => "length".to_string(),
                "" => String::new(),
                _ => "stop".to_string(),
            },
            usage: Some(Usage { prompt: self.prompt, cached: self.cached, completion: self.completion, tokens_per_second: None, window: None }),
            ..Completion::default()
        };
        let mut sent_back = Vec::new();
        for (mut block, partial) in self.blocks.into_iter().zip(self.partial) {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => completion.content.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
                "thinking" => {}
                "tool_use" => {
                    // With eager input streaming the JSON is not checked by the server, and a call cut by max_tokens is not whole.
                    if completion.finish == "length" {
                        continue;
                    }
                    let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let arguments = if partial.is_empty() { "{}".to_string() } else { partial };
                    let input: Value = serde_json::from_str(&arguments).unwrap_or_else(|_| json!({}));
                    block.insert("input".to_string(), input);
                    completion.tool_calls.push(ToolCall { id, kind: "function".into(), function: FunctionCall { name, arguments } });
                }
                _ => {}
            }
            if !block.is_empty() {
                sent_back.push(Value::Object(block));
            }
        }
        // A reasoning summary is shown; what goes back is the blocks themselves.
        completion.reasoning.clear();
        if !sent_back.is_empty() {
            completion.blocks = Some(Value::Array(sent_back));
        }
        Ok(completion)
    }
}

fn reason_is_refusal(reason: &str) -> bool {
    reason == "refusal"
}

impl Anthropic {
    pub fn new(base_url: &str, key: String) -> Result<Anthropic, String> {
        Ok(Anthropic { base: Url::parse(base_url)?, key, max_tokens: MAX_TOKENS })
    }

    pub fn with_max_tokens(mut self, max_tokens: u64) -> Anthropic {
        if max_tokens > 0 {
            self.max_tokens = max_tokens.min(MAX_TOKENS);
        }
        self
    }

    /// `model`: the beta of fallbacks goes with the models that take them.
    fn headers(&self, model: &str) -> Vec<(String, String)> {
        let mut headers = vec![("x-api-key".to_string(), self.key.clone()), ("anthropic-version".to_string(), API_VERSION.to_string())];
        if takes_fallbacks(model) {
            headers.push(("anthropic-beta".to_string(), FALLBACK_BETA.to_string()));
        }
        headers
    }

    /// Lists available models from `GET /v1/models` when the endpoint supports it.
    pub fn models(&self) -> Result<Vec<String>, String> {
        let cancel = AtomicBool::new(false);
        let url = self.base.join("models");
        let mut response = http::request("GET", &url, &self.headers(""), None, Duration::from_secs(10), &cancel).map_err(|failure| LlmError::from(failure).to_string())?;
        if response.status != 200 {
            return Ok(Vec::new());
        }
        let text = response.text().map_err(|failure| LlmError::from(failure).to_string())?;
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(value.get("data").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|item| item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string))
            .collect())
    }

    /// The model's input context and output token cap from the Models API.
    /// Compatible proxies that only serve `/v1/messages` (returning 404/405/501) fall back to defaults.
    pub fn model_limits(&self, model: &str) -> Result<(u64, u64), String> {
        let cancel = AtomicBool::new(false);
        let url = self.base.join(&format!("models/{model}"));
        let mut response = http::request("GET", &url, &self.headers(model), None, Duration::from_secs(10), &cancel).map_err(|failure| LlmError::from(failure).to_string())?;
        let status = response.status;
        let text = response.text().map_err(|failure| LlmError::from(failure).to_string())?;
        if matches!(status, 404 | 405 | 501) {
            return Ok((DEFAULT_CONTEXT, MAX_TOKENS));
        }
        if status != 200 {
            return Err(classify(status, &text).without(&self.key).to_string());
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| llm::UNREADABLE.to_string())?;
        let context = value.get("max_input_tokens").and_then(Value::as_u64).unwrap_or(DEFAULT_CONTEXT);
        let max_out = value.get("max_tokens").and_then(Value::as_u64).unwrap_or(MAX_TOKENS).clamp(1, MAX_TOKENS);
        Ok((context, max_out))
    }

    /// The model's context, from the Models API.
    pub fn context_of(&self, model: &str) -> Result<u64, String> {
        Ok(self.model_limits(model)?.0)
    }
}

impl Provider for Anthropic {
    fn wide_tools(&self) -> bool {
        true
    }

    /// The Messages API streams a tool call's input as it is written.
    fn shows_calls_as_written(&self) -> bool {
        true
    }

    /// 5 MB as base64 is what it takes of one; past 2000 pixels a request of many pictures is refused.
    fn image_limit(&self) -> ImageLimit {
        ImageLimit { side: 2000, bytes: 3_750_000 }
    }

    fn images_in_tool_results(&self) -> bool {
        true
    }

    /// Cloud API requests are billed per call; never send unsolicited prefix warm-ups.
    fn idle(&self) -> bool {
        false
    }

    fn warm(&self, _request: &Request, _cancel: &AtomicBool, _on: &mut dyn FnMut(Delta)) -> Result<Completion, LlmError> {
        Err(LlmError::Cancelled)
    }

    fn stream(&self, request: &Request, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Result<Completion, LlmError> {
        let text = request_body_with_limit(request, self.max_tokens).to_string();
        let url = self.base.join("messages");
        // (extra headers are ignored by the API)
        let mut headers = self.headers(request.model);
        headers.extend(request.request_id.and_then(llm::request_id_header));
        let mut response = http::request("POST", &url, &headers, Some(&text), Duration::from_secs(20), cancel)?;
        if response.status != 200 {
            let status = response.status;
            return Err(classify(status, &response.text()?).without(&self.key));
        }
        let mut assembly = Assembly::default();
        let mut pending = Vec::new();
        while let Some(bytes) = response.next()? {
            pending.extend_from_slice(&bytes);
            while let Some(at) = pending.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=at).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim_end().strip_prefix("data:") else { continue };
                assembly.event(data.trim_start(), on).map_err(|error| error.without(&self.key))?;
            }
        }
        if !pending.is_empty() {
            let line = String::from_utf8_lossy(&pending);
            if let Some(data) = line.trim_end().strip_prefix("data:") {
                assembly.event(data.trim_start(), on).map_err(|error| error.without(&self.key))?;
            }
        }
        // No word of why it stopped: the connection went in the middle of the answer, which is not an answer to keep as said.
        if assembly.stop.is_empty() && assembly.refused.is_none() {
            return Err(LlmError::Transient(llm::SERVER_GONE.to_string()));
        }
        assembly.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(events: &[Value]) -> Assembly {
        let mut assembly = Assembly::default();
        for event in events {
            assembly.event(&event.to_string(), &mut |_| {}).unwrap();
        }
        assembly
    }

    /// An answer whose connection went before it said why it stopped is not one: it is asked again, not kept as said.
    #[test]
    fn an_answer_cut_off_before_its_stop_is_not_taken_for_one() {
        use std::io::{Read, Write};
        let answer = |events: &[Value]| -> Result<Completion, LlmError> {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let body: String = events.iter().map(|event| format!("event: x\ndata: {event}\n\n")).collect();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut block = [0u8; 65536];
                while let Ok(count @ 1..) = stream.read(&mut block) {
                    request.extend_from_slice(&block[..count]);
                    let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                    let head = String::from_utf8_lossy(&request[..at]).to_lowercase();
                    let length: usize = head.lines().find_map(|line| line.strip_prefix("content-length: ")?.parse().ok()).unwrap_or(0);
                    if request.len() >= at + 4 + length {
                        break;
                    }
                }
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                while matches!(stream.read(&mut block), Ok(count) if count > 0) {}
            });
            let claude = Anthropic::new(&format!("http://127.0.0.1:{port}/v1"), "k".into()).unwrap();
            let messages = [Message::text("user", "hi")];
            claude.stream(&Request { model: "m", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None }, &AtomicBool::new(false), &mut |_| {})
        };
        let start = [
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Half of"}}),
        ];
        assert!(matches!(answer(&start), Err(LlmError::Transient(_))));
        let whole: Vec<Value> = start.iter().cloned().chain([json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}), json!({"type": "message_stop"})]).collect();
        assert_eq!(answer(&whole).unwrap().content, "Half of");
    }

    /// Claude's API ignores a header it does not know, so the name of a request goes to it as it goes to any server.
    #[test]
    fn a_request_is_named_in_a_header_here_too() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (mut request, mut block) = (Vec::new(), [0u8; 65536]);
            let head = loop {
                let count = stream.read(&mut block).unwrap();
                request.extend_from_slice(&block[..count]);
                let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&request[..at]).to_lowercase();
                let length: usize = head.lines().find_map(|line| line.strip_prefix("content-length: ")?.parse().ok()).unwrap_or(0);
                if request.len() >= at + 4 + length {
                    break head;
                }
            };
            told.send(head).unwrap();
            let body = format!("data: {}\n\ndata: {}\n\n", json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}), json!({"type": "message_stop"}));
            let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            while matches!(stream.read(&mut block), Ok(count) if count > 0) {}
        });
        let claude = Anthropic::new(&format!("http://127.0.0.1:{port}/v1"), "k".into()).unwrap();
        let messages = [Message::text("user", "hi")];
        claude.stream(&Request { model: "m", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: Some("20261105-120000/4") }, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let head = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.lines().any(|line| line == "x-request-id: 20261105-120000/4") && head.contains("x-api-key: k"), "{head}");
    }

    #[test]
    fn thinking_and_calls_come_back_as_they_were_sent() {
        let completion = feed(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 10}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hm"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Reading."}}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t1", "name": "read_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\""}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": ":\"a\"}"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
        ]).finish().unwrap();
        assert_eq!(completion.finish, "tool_calls");
        assert_eq!(completion.content, "Reading.");
        assert_eq!(completion.tool_calls[0].function.arguments, "{\"path\":\"a\"}");
        let usage = completion.usage.clone().unwrap();
        assert_eq!((usage.prompt, usage.cached, usage.completion), (115, Some(100), 9));
        let message = completion.message();
        let blocks = assistant_blocks(&message);
        assert_eq!(blocks[0], json!({"type": "thinking", "thinking": "hm", "signature": "sig"}));
        assert_eq!(blocks[2]["input"], json!({"path": "a"}));
    }

    /// Thinking and text that come in many pieces are put together in place, as they came, and a block that started without the field
    /// (or with another kind of value in it) takes its first piece as the whole of it.
    #[test]
    fn many_pieces_of_thinking_and_text_are_put_together_as_they_came() {
        let mut events = vec![
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": null}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}),
        ];
        let (mut thought, mut said) = (String::new(), String::new());
        for piece in 0..2000 {
            let (thinking, text) = (format!("t{piece} "), format!("{piece}語 "));
            events.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": thinking}}));
            events.push(json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": text}}));
            thought.push_str(&thinking);
            said.push_str(&text);
        }
        events.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "si"}}));
        events.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "g"}}));
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}));
        let completion = feed(&events).finish().unwrap();
        assert_eq!(completion.content, said);
        let blocks = assistant_blocks(&completion.message());
        assert_eq!((blocks[0]["thinking"].as_str(), blocks[0]["signature"].as_str()), (Some(thought.as_str()), Some("sig")));
        assert_eq!(blocks[1]["text"].as_str(), Some(said.as_str()));
    }

    #[test]
    fn a_call_cut_by_the_limit_is_not_sent_back_and_broken_input_stays_broken_for_the_gate() {
        let cut = feed(&[
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "create_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"pa"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}),
        ]).finish().unwrap();
        assert_eq!(cut.finish, "length");
        assert!(cut.tool_calls.is_empty() && cut.blocks.is_none());
        let broken = feed(&[
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "create_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"pa"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
        ]).finish().unwrap();
        assert_eq!(broken.tool_calls[0].function.arguments, "{\"pa");
        assert!(serde_json::from_str::<Value>(&broken.tool_calls[0].function.arguments).is_err());
    }

    #[test]
    fn a_refusal_discards_the_partial_answer_and_says_why() {
        let result = feed(&[
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"}}}),
        ]).finish();
        match result {
            Err(LlmError::Rejected(message)) => assert!(message.contains("cyber")),
            other => panic!("{:?}", other.map(|completion| completion.finish)),
        }
    }

    #[test]
    fn a_servers_fallback_block_goes_back_with_the_rest() {
        let completion = feed(&[
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "hi"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        ]).finish().unwrap();
        assert_eq!(completion.finish, "stop");
        assert_eq!(completion.blocks.unwrap()[0]["type"], "fallback");
    }

    #[test]
    fn a_conversation_converts_with_one_message_of_results() {
        let call = |id: &str| ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() } };
        let messages = [
            Message::text("system", "prompt"),
            Message::text("user", "hi"),
            Message { role: "assistant".into(), content: Some("ok".into()), reasoning_content: Some("from another model".into()), tool_calls: Some(vec![call("1"), call("2")]), ..Message::default() },
            Message::tool_result("1", "fine"),
            Message::tool_result("2", "error: no such file"),
        ];
        let (system, out) = convert(&messages);
        assert_eq!(system, "prompt");
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["content"][1]["input"], json!({"path": "a"}));
        assert!(!out[1].to_string().contains("from another model"), "another model's reasoning is not thinking");
        assert_eq!(out[2]["content"].as_array().unwrap().len(), 2);
        assert!(out[2]["content"][0].get("is_error").is_none());
        assert_eq!(out[2]["content"][1]["is_error"], true);
    }

    #[test]
    fn a_request_is_what_the_current_api_takes() {
        let schemas = crate::tools::schemas();
        let messages = [Message::text("system", "s"), Message::text("user", "hi")];
        let body = request_body(&Request { model: DEFAULT_MODEL, messages: &messages, tools: Some(&schemas), effort: Some("none"), images: None, japanese_letters: false, request_id: None });
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["system"], "s");
        assert_eq!(body["tools"].as_array().unwrap().len(), 19);
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert!(body["tools"][0].get("input_schema").is_some());
        for field in ["temperature", "top_p", "top_k", "tool_choice"] {
            assert!(body.get(field).is_none(), "{field}");
        }
    }

    /// Server-side fallbacks go with the models that take them, by id (with or without a date), and with no other.
    #[test]
    fn fallbacks_go_with_the_models_that_take_them_and_with_no_other() {
        let messages = [Message::text("user", "hi")];
        let body = |model: &str| request_body(&Request { model, messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None });
        let key = || Anthropic::new(DEFAULT_URL, "k".to_string()).unwrap();
        for model in ["claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5", "claude-fable-5-1", "claude-mythos-5-1", "claude-opus-5-5-20261001"] {
            assert_eq!(body(model)["fallbacks"], "default", "{model}");
            assert!(key().headers(model).contains(&("anthropic-beta".to_string(), FALLBACK_BETA.to_string())), "{model}");
        }
        for model in ["claude-haiku-5-5", "claude-haiku-5-5-20261001", "claude-opus-4-1", "claude-sonnet-5", "claude-opus-50", "claude-opus-5x", ""] {
            assert!(body(model).get("fallbacks").is_none(), "{model}");
            let headers = key().headers(model);
            assert!(!headers.iter().any(|(name, _)| name == "anthropic-beta") && headers.iter().any(|(name, _)| name == "x-api-key") && headers.iter().any(|(name, _)| name == "anthropic-version"), "{model}");
        }
        // the rest of the body is the same for them all
        assert_eq!(body("claude-haiku-5-5")["thinking"], body("claude-opus-5-5")["thinking"]);
    }

    /// A key the API does not know is a refused key; a good key that is not allowed something is the API's own reason.
    #[test]
    fn a_403_keeps_the_apis_reason_and_a_401_is_a_refused_key() {
        let reason = |status: u16, body: &str| match classify(status, body) {
            LlmError::Rejected(text) => text,
            other => panic!("{other:?}"),
        };
        // (the sentence is the app's, and the API's own line is under it)
        let refused = |line: &str| format!("{}\n{line}", llm::KEY_REFUSED);
        assert_eq!(reason(401, r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#), refused("invalid x-api-key"));
        assert_eq!(reason(403, r#"{"error":{"type":"permission_error","message":"Your organization may not use claude-opus-5-5"}}"#), "Claude: Your organization may not use claude-opus-5-5");
        assert_eq!(reason(403, r#"{"error":{"type":"permission_error","message":"This beta is not enabled for your organization"}}"#), "Claude: This beta is not enabled for your organization");
        // (a status with no type in the body, and a type with no status)
        assert_eq!(reason(401, "denied"), refused("denied"));
        assert_eq!(reason(403, "forbidden"), "Claude: forbidden");
        assert_eq!(reason(400, r#"{"error":{"type":"authentication_error","message":"bad"}}"#), refused("bad"));
        assert_eq!(reason(400, r#"{"error":{"type":"permission_error","message":"nope"}}"#), "Claude: nope");
    }


    /// The API's own line goes under the app's sentence, as a server's does, with no key or header in it.
    #[test]
    fn what_the_api_said_goes_under_the_apps_sentence_with_no_key_in_it() {
        let under = |error: LlmError, sentence: &str, line: &str| {
            let text = error.to_string();
            assert_eq!((llm::sentence_of(&text), llm::line_under(&text)), (sentence, Some(line)), "{text}");
        };
        under(classify(429, r#"{"error":{"type":"rate_limit_error","message":"This request would exceed your rate limit"}}"#), llm::SERVER_BUSY, "This request would exceed your rate limit");
        under(classify(529, r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#), llm::SERVER_BUSY, "Overloaded");
        under(classify(400, r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 2000000 tokens > 1000000 maximum"}}"#), llm::CONTEXT_FULL, "prompt is too long: 2000000 tokens > 1000000 maximum");
        under(classify(400, r#"{"error":{"type":"invalid_request_error","message":"image input is not supported by this model"}}"#), llm::NO_VISION, "image input is not supported by this model");
        // A web page is not the API's.
        assert_eq!(classify(429, "<html>overloaded</html>").to_string(), llm::SERVER_BUSY);
        assert_eq!(classify(403, "<html>forbidden</html>").to_string(), "Claude: (no details)");
        assert_eq!(classify(401, "<html>denied</html>").to_string(), llm::KEY_REFUSED);
        // The key is not in what is shown: not as the API quotes it, not as the key this request was sent with.
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456";
        let said = classify(401, &json!({"error": {"type": "authentication_error", "message": format!("invalid x-api-key: {key}")}}).to_string()).to_string();
        assert!(!said.contains(key) && llm::sentence_of(&said) == llm::KEY_REFUSED, "{said}");
        let said = classify(403, &json!({"error": {"type": "permission_error", "message": format!("Authorization: Bearer {key}")}}).to_string()).to_string();
        assert!(!said.contains(key) && said.starts_with("Claude: "), "{said}");
        let own = Anthropic::new("http://127.0.0.1:1", "a plain key of mine".to_string()).unwrap();
        let said = classify(401, r#"{"error":{"type":"authentication_error","message":"no such key: a plain key of mine"}}"#).without(&own.key).to_string();
        assert_eq!(llm::line_under(&said), Some("no such key: [hidden]"));
    }
    #[test]
    fn errors_are_told_apart() {
        assert!(matches!(classify(429, r#"{"error":{"type":"rate_limit_error","message":"slow"}}"#), LlmError::Transient(_)));
        assert!(matches!(classify(529, r#"{"error":{"type":"overloaded_error","message":"busy"}}"#), LlmError::Transient(_)));
        assert!(matches!(classify(401, r#"{"error":{"type":"authentication_error","message":"bad key"}}"#), LlmError::Rejected(_)));
        assert!(matches!(classify(400, r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 2000000 tokens"}}"#), LlmError::Overflow(_)));
    }

    #[test]
    fn anthropic_never_runs_prefix_warmups() {
        let client = Anthropic::new("http://127.0.0.1:1", "sk-ant-test".into()).unwrap();
        assert!(!client.idle());
        let messages = [Message::text("user", ".")];
        let request = Request { model: DEFAULT_MODEL, messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        assert!(matches!(client.warm(&request, &AtomicBool::new(false), &mut |_| {}), Err(LlmError::Cancelled)));
    }

    #[test]
    fn convert_in_separates_system_messages_and_merges_adjacent_users() {
        let messages = [
            Message::text("system", "first"),
            Message::text("system", "second"),
            Message::text("user", "hello"),
            Message::text("user", "follow-up"),
        ];
        let (system, out) = convert_in(&messages, None);
        assert_eq!(system, "first\n\nsecond");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], "user");
        assert_eq!(out[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn context_of_falls_back_on_404_proxy() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}");
        });
        let client = Anthropic::new(&format!("http://127.0.0.1:{port}/v1"), "k".into()).unwrap();
        assert_eq!(client.model_limits("custom-claude").unwrap(), (DEFAULT_CONTEXT, MAX_TOKENS));
    }
}
