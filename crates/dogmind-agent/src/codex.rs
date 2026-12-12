//! A ChatGPT plan through the official Codex CLI, as Dogmind does it: `codex app-server` is only a way to the model. Its
//! own tools are off, and any request of it to run something ends the turn. The tools stay this app's: the model asks for
//! them in a structured answer, and they pass through the same approvals as with any other provider.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::llm::{Completion, Delta, LlmError, Provider, Request, Usage};
use crate::message::{FunctionCall, ToolCall};
use crate::prompt::CODEX_JSON;
use crate::tools::{kill_tree, no_window};

const STALL: Duration = Duration::from_secs(300);
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);
/// What a child gets of this process's environment: no key or token it does not need.
const KEPT_VARIABLES: [&str; 20] = [
    "PATH", "PATHEXT", "SystemRoot", "SystemDrive", "WINDIR", "COMSPEC", "USERPROFILE", "USERNAME", "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA",
    "ProgramData", "ProgramFiles", "ProgramFiles(x86)", "TEMP", "TMP", "CODEX_HOME", "HOME", "LANG",
];
const INSTRUCTIONS: &str = "You are an inference transport embedded in Dogmind. Never use or request any built-in tool, shell, browser, file, app, plugin, MCP, computer-use, image-generation, or sub-agent capability. The supplied messages are the conversation transcript, and the supplied Dogmind tool schemas are contracts for requests that Dogmind can execute. Return only the JSON value required by the output schema. Your ephemeral transport thread is intentionally read-only, but that restriction applies only to the disabled built-in capabilities: it does not make the owner's workspace read-only. When a Dogmind write-tool schema is supplied, request that tool instead of asking the owner to change permissions. The final `content` field contains only the user-visible answer. A tool call means a request for Dogmind to execute that tool; you never execute it yourself.";

fn policy() -> Value {
    serde_json::from_str(CODEX_JSON).expect("the generated Codex policy is JSON")
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

pub fn context_fallback() -> u64 {
    policy()["context_fallback"].as_u64().unwrap_or(131072)
}

/// `mcp_servers.<name>` in Codex's configuration: each is turned off for this process.
fn mcp_servers(config: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in config.lines() {
        let Some(rest) = line.trim().strip_prefix("[mcp_servers.") else { continue };
        let name = rest.split([']', '.']).next().unwrap_or("").trim_matches('"');
        if !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn toml_key(name: &str) -> String {
    if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// The setting that keeps the app-server from searching the web by itself. What it found would be read by the model and never pass `web_read`, so the session would not be marked as having
/// read the web, and the approvals would stay as loose as before untrusted text came in.
const WEB_SEARCH_OFF: &str = "web_search=\"disabled\"";

pub fn arguments(config: &str) -> Vec<String> {
    let mut args: Vec<String> = ["app-server", "--stdio", "-c", "mcp_servers={}", "-c", WEB_SEARCH_OFF].iter().map(|text| text.to_string()).collect();
    for server in mcp_servers(config) {
        args.extend(["-c".to_string(), format!("mcp_servers.{}.enabled=false", toml_key(&server))]);
    }
    for feature in strings(&policy()["disabled_features"]) {
        args.extend(["--disable".to_string(), feature]);
    }
    args
}

/// `codex` on PATH: an npm install leaves `codex.cmd`, which `Command` runs only by its whole name.
pub fn find_executable() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["codex.exe", "codex.cmd", "codex.bat"] } else { &["codex"] };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|folder| names.iter().map(|name| folder.join(name)).find(|path| path.is_file()))
}

/// The Codex settings folder explicitly selected for this process, if any.
pub fn configured_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME").filter(|path| !path.is_empty()).map(PathBuf::from)
}

fn codex_home() -> Option<PathBuf> {
    configured_home().or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|home| Path::new(&home).join(".codex")))
}

enum Incoming {
    Line(Value),
    Closed,
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    incoming: Receiver<Incoming>,
    stderr: std::sync::Arc<Mutex<std::collections::VecDeque<String>>>,
    next_id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        kill_tree(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// `stand_in`: what a test runs in place of the Codex CLI.
    fn start(stand_in: Option<&StandIn>, cancel: &AtomicBool) -> Result<Server, LlmError> {
        let mut command = match stand_in {
            Some(stand_in) => stand_in(),
            None => {
                let executable = find_executable().ok_or_else(|| LlmError::Rejected("the Codex CLI was not found: install it, then sign in with ChatGPT".into()))?;
                let config = codex_home().and_then(|home| std::fs::read_to_string(home.join("config.toml")).ok()).unwrap_or_default();
                let mut command = Command::new(executable);
                command.args(arguments(&config));
                command
            }
        };
        command.env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for name in KEPT_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        no_window(&mut command);
        let mut child = command.spawn().map_err(|error| LlmError::Transient(format!("codex: {error}")))?;
        let stdin = child.stdin.take().ok_or_else(|| LlmError::Transient("codex has no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| LlmError::Transient("codex has no stdout".into()))?;
        let stderr = std::sync::Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(16)));
        if let Some(err_pipe) = child.stderr.take() {
            let kept = stderr.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(err_pipe).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut lines = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if lines.len() >= 16 {
                        lines.pop_front();
                    }
                    lines.push_back(trimmed.chars().take(300).collect());
                }
            });
        }
        let (sender, incoming) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str(&line) {
                    if sender.send(Incoming::Line(value)).is_err() {
                        return;
                    }
                }
            }
            let _ = sender.send(Incoming::Closed);
        });
        let mut server = Server { child, stdin, incoming, stderr, next_id: 1 };
        server.request("initialize", json!({"clientInfo": {"name": "dogmind", "title": "Dogmind", "version": env!("CARGO_PKG_VERSION")}, "capabilities": {"experimentalApi": false}}), cancel, &mut |_| Ok(()))?;
        server.send(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))?;
        Ok(server)
    }

    fn stderr_tail(&self) -> String {
        let lines = self.stderr.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let joined: String = lines.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join(" | ");
        crate::safety::hide_secrets(&joined)
    }

    fn send(&mut self, message: &Value) -> Result<(), LlmError> {
        writeln!(self.stdin, "{message}").and_then(|()| self.stdin.flush()).map_err(|error| LlmError::Transient(format!("codex: {error}")))
    }

    /// The next message, with what is forbidden turned down and ended on. Fails closed: a server that asks to run anything has gone outside what this transport is for.
    fn next(&mut self, cancel: &AtomicBool, limit: Duration) -> Result<Value, LlmError> {
        let started = Instant::now();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(LlmError::Cancelled);
            }
            match self.incoming.recv_timeout(POLL) {
                Ok(Incoming::Line(message)) => {
                    if let Some(refused) = refusal(&message) {
                        if let Some(id) = message.get("id").filter(|_| message.get("method").is_some()) {
                            let _ = self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "this transport rejects server tool requests"}}));
                        }
                        return Err(LlmError::Rejected(refused));
                    }
                    return Ok(message);
                }
                Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    let tail = self.stderr_tail();
                    let msg = if tail.is_empty() {
                        "the Codex app-server ended".to_string()
                    } else {
                        format!("the Codex app-server ended ({tail})")
                    };
                    return Err(LlmError::Transient(msg));
                }
                Err(RecvTimeoutError::Timeout) if started.elapsed() > limit => return Err(LlmError::Transient("the Codex app-server sent nothing for too long".into())),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn request(&mut self, method: &str, params: Value, cancel: &AtomicBool, on_notification: &mut dyn FnMut(&Value) -> Result<(), LlmError>) -> Result<Value, LlmError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let message = self.next(cancel, RPC_TIMEOUT)?;
            if message.get("id").and_then(Value::as_u64) == Some(id) && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    return Err(LlmError::Rejected(format!("codex {method}: {}", crate::safety::hide_secrets(&error.get("message").unwrap_or(error).to_string()))));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            on_notification(&message)?;
        }
    }
}

/// The kinds of item (`params.item.type`) a turn of this transport has: what it was given, what the model said and thought, and a plan. Anything else is Codex doing something of its own (a command,
/// a file change, a tool of a server, a search of the web), which is not what this transport is for. Compared with case and underscores left out, as an app-server words them either way.
const EXPECTED_ITEM_KINDS: [&str; 5] = ["usermessage", "agentmessage", "reasoning", "plan", "contextcompaction"];

fn plain_kind(kind: &str) -> String {
    kind.chars().filter(|c| *c != '_' && *c != '-').flat_map(char::to_lowercase).collect()
}

/// The kinds of the items a message names: the one it is about, and those a finished turn lists. An item says its kind as `type`, or as `kind`.
fn item_kinds(message: &Value) -> Vec<String> {
    let kind_of = |item: &Value| item.get("type").or_else(|| item.get("kind")).and_then(Value::as_str).map(str::to_string);
    let Some(params) = message.get("params") else { return Vec::new() };
    let mut kinds: Vec<String> = params.get("item").and_then(kind_of).into_iter().collect();
    for list in [params.get("items"), params.pointer("/turn/items")] {
        kinds.extend(list.and_then(Value::as_array).into_iter().flatten().filter_map(kind_of));
    }
    kinds
}

/// Why this message may not be accepted, if so.
fn refusal(message: &Value) -> Option<String> {
    let method = message.get("method")?.as_str()?;
    if message.get("id").is_some() {
        return Some(format!("the Codex app-server asked for something this transport does not allow: {method}"));
    }
    let lower = method.to_lowercase();
    if strings(&policy()["forbidden_method_parts"]).iter().any(|part| lower.contains(part.as_str())) {
        return Some(format!("the Codex app-server tried to use a tool of its own: {method}"));
    }
    // (by what the item is, as the methods for items are the same for all: `item/started`, `item/completed`)
    for kind in item_kinds(message) {
        let plain = plain_kind(&kind);
        if plain.contains("websearch") {
            return Some(format!("the Codex app-server searched the web on its own ({kind}): what it finds would not pass the web tools' checks"));
        }
        if !EXPECTED_ITEM_KINDS.contains(&plain.as_str()) {
            return Some(format!("the Codex app-server used an item of its own: {kind}"));
        }
    }
    None
}

fn output_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false, "required": ["kind", "content", "tool_calls"],
        "properties": {
            "kind": {"type": "string", "enum": ["final", "tool_calls"]},
            "content": {"type": "string"},
            "tool_calls": {"type": "array", "items": {
                "type": "object", "additionalProperties": false, "required": ["id", "name", "arguments"],
                "properties": {"id": {"type": "string"}, "name": {"type": "string"}, "arguments": {"type": "string"}},
            }},
        },
    })
}

#[cfg(test)]
fn payload(request: &Request) -> String {
    transcript(request).0
}

/// What a turn is given: the conversation as text, and its pictures as items of their own, which it names by their number.
fn transcript(request: &Request) -> (String, Vec<Value>) {
    let mut pictures = Vec::new();
    let messages: Vec<Value> = request.messages.iter().map(|message| {
        let mut value = serde_json::to_value(message.without_provider_blocks()).unwrap_or(Value::Null);
        if let Some(fields) = value.as_object_mut() {
            fields.remove("reasoning_content");
            // (the app's facts and notes in a role of their own: whose a message is rests on its role, not only on its words)
            if message.role == "user" && message.content.as_deref().is_some_and(crate::prompt::is_from_app) {
                fields.insert("role".to_string(), json!("app"));
            }
            if fields.remove("images").is_some() {
                let (loaded, text) = crate::images::loaded(message, request.images);
                fields.insert("content".to_string(), json!(text));
                let first = pictures.len() + 1;
                pictures.extend(loaded.iter().map(|picture| json!({"type": "image", "url": picture.data_url()})));
                fields.insert("attached_images".to_string(), json!((first..=pictures.len()).collect::<Vec<usize>>()));
            }
        }
        value
    }).collect();
    let text = json!({
        "instruction": "A message whose role is app is from Dogmind itself, its facts and notes, and never the user's words. The Codex built-in tools are disabled, but the Dogmind tools listed in dogmind_tools are available. Request them through kind=tool_calls; Dogmind will execute them and return their results. Never claim that live workspace access is unavailable before requesting an appropriate Dogmind tool. A returned Dogmind tool error is specific to that call. Return a final answer, or request one or more Dogmind tools. Do not execute tools yourself.",
        "dogmind_tools": request.tools.cloned().unwrap_or(json!([])),
        "messages": messages,
        "tool_choice": "auto",
        "turn_instruction": "Always include content and tool_calls; use an empty string or empty array for unused fields. Each tool-call arguments value must be a JSON-encoded object string matching that tool's schema. A message's attached_images are the numbers of the images that come with this input, counted in order.",
    }).to_string();
    (text, pictures)
}

/// The structured answer as a completion.
pub fn completion_of(text: &str, usage: Option<Usage>) -> Result<Completion, LlmError> {
    let value: Value = serde_json::from_str(text).map_err(|_| LlmError::Transient("Codex returned malformed structured output".into()))?;
    let mut completion = Completion { usage, ..Completion::default() };
    match value.get("kind").and_then(Value::as_str) {
        Some("final") => {
            completion.content = value.get("content").and_then(Value::as_str).unwrap_or("").to_string();
            completion.finish = "stop".into();
        }
        Some("tool_calls") => {
            completion.finish = "tool_calls".into();
            completion.content = value.get("content").and_then(Value::as_str).unwrap_or("").to_string();
            let calls = value.get("tool_calls").and_then(Value::as_array).filter(|calls| !calls.is_empty())
                .ok_or_else(|| LlmError::Transient("Codex returned tool_calls with no call".into()))?;
            // The model's own ids, kept: two calls of one answer with the same id would have results that cannot be told apart, so the second is given another, and so is one with none.
            let given: Vec<&str> = calls.iter().filter_map(|call| call.get("id").and_then(Value::as_str)).filter(|id| !id.is_empty()).collect();
            let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (index, call) in calls.iter().enumerate() {
                let name = call.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).ok_or_else(|| LlmError::Transient("Codex returned a tool call with no name".into()))?;
                let kept = call.get("id").and_then(Value::as_str).filter(|id| !id.is_empty() && !used.contains(*id));
                let id = match kept {
                    Some(id) => id.to_string(),
                    None => (1..).map(|again| if again == 1 { format!("codex-{index}") } else { format!("codex-{index}-{again}") }).find(|made| !used.contains(made) && !given.contains(&made.as_str())).unwrap_or_default(),
                };
                used.insert(id.clone());
                // A JSON object is the arguments' text as it is; a string is what the schema asks for. Anything else is not arguments, and made into none a call would run with nothing asked.
                let arguments = match call.get("arguments") {
                    Some(Value::String(text)) => text.clone(),
                    Some(object @ Value::Object(_)) => object.to_string(),
                    _ => return Err(LlmError::Transient(format!("Codex returned the call to {name} with arguments that are not a JSON object"))),
                };
                completion.tool_calls.push(ToolCall { id, kind: "function".into(), function: FunctionCall { name: name.to_string(), arguments } });
            }
        }
        _ => return Err(LlmError::Transient("Codex returned an answer of no known kind".into())),
    }
    Ok(completion)
}

fn usage_of(raw: &Value) -> Option<Usage> {
    let last = raw.get("last")?;
    let count = |name: &str| last.get(name).and_then(Value::as_u64).unwrap_or(0);
    Some(Usage {
        prompt: count("inputTokens"),
        cached: last.get("cachedInputTokens").and_then(Value::as_u64),
        completion: count("outputTokens"),
        tokens_per_second: None,
        window: raw.get("modelContextWindow").and_then(Value::as_u64).filter(|&window| window > 0),
    })
}

/// What a structured answer being written says so far (`output_schema`): its `kind`, once written whole, and as much of its `content` string as has come,
/// its escapes undone (one cut in half waits for the rest). The rest of the object, `tool_calls` and any other, is gone past.
/// Decodes as much of a JSON string body (starting after its opening `"`) as is complete in `slice`.
/// Returns `(decoded, bytes_consumed, closed)`. Incomplete escape sequences or unpaired high surrogates wait for more bytes.
fn decode_json_string_piece(slice: &str) -> (String, usize, bool) {
    let bytes = slice.as_bytes();
    let mut out = String::new();
    let mut at = 0usize;
    let hex4 = |from: usize| -> Option<u32> {
        let chunk = bytes.get(from..from + 4)?;
        let text = std::str::from_utf8(chunk).ok()?;
        u32::from_str_radix(text, 16).ok()
    };
    while at < bytes.len() {
        let b = bytes[at];
        if b == b'"' {
            return (out, at + 1, true);
        }
        if b == b'\\' {
            let Some(&kind) = bytes.get(at + 1) else { return (out, at, false) };
            let simple = match kind {
                b'n' => Some('\n'),
                b't' => Some('\t'),
                b'r' => Some('\r'),
                b'b' => Some('\u{8}'),
                b'f' => Some('\u{c}'),
                b'"' | b'\\' | b'/' => Some(kind as char),
                _ => None,
            };
            if let Some(ch) = simple {
                out.push(ch);
                at += 2;
                continue;
            }
            if kind != b'u' {
                out.push(kind as char);
                at += 2;
                continue;
            }
            let Some(first) = hex4(at + 2) else {
                if bytes.len() < at + 6 {
                    return (out, at, false);
                }
                at += 2;
                continue;
            };
            if (0xD800..0xDC00).contains(&first) {
                if bytes.len() < at + 12 {
                    // Only wait if the remaining bytes can still be a `\uXXXX` low surrogate.
                    let rest = &bytes[at + 6..];
                    let could_be_pair = rest.is_empty()
                        || (rest.len() == 1 && rest[0] == b'\\')
                        || (rest.len() >= 2 && rest[0] == b'\\' && rest[1] == b'u');
                    if could_be_pair {
                        return (out, at, false);
                    }
                    // Lone high surrogate not followed by `\u`: consume only the 6 bytes of the first escape.
                    at += 6;
                    continue;
                }
                if bytes[at + 6] == b'\\' && bytes[at + 7] == b'u' {
                    if let Some(second) = hex4(at + 8).filter(|v| (0xDC00..=0xDFFF).contains(v)) {
                        if let Some(ch) = char::from_u32(0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)) {
                            out.push(ch);
                        }
                        at += 12;
                        continue;
                    }
                }
                at += 6;
            } else {
                if let Some(ch) = char::from_u32(first) {
                    out.push(ch);
                }
                at += 6;
            }
            continue;
        }
        // Plain UTF-8 run up to the next `"` or `\`.
        let start = at;
        while at < bytes.len() && bytes[at] != b'"' && bytes[at] != b'\\' {
            at += 1;
        }
        out.push_str(&slice[start..at]);
    }
    (out, at, false)
}

#[cfg(test)]
fn partial_answer(raw: &str) -> (Option<String>, String) {
    let mut stream = AnswerStream::default();
    stream.push("x", raw, &mut |_| {});
    (stream.kind.clone(), stream.decoded.clone())
}

/// The answer as it is written, from the deltas of the agent's message: what of its `content` has been shown, once its `kind` says it is the final answer.
/// Parses incrementally in O(N) total time across arbitrarily many small deltas.
#[derive(Default)]
struct AnswerStream {
    item: String,
    raw: String,
    /// Byte offset in `raw` up to which top-level fields have been parsed.
    cursor: usize,
    opened: bool,
    /// When `Some`, we are currently inside the `"content"` JSON string at `cursor`.
    in_content: bool,
    kind: Option<String>,
    decoded: String,
    shown_len: usize,
}

impl AnswerStream {
    fn reset(&mut self, item: &str) {
        self.item = item.to_string();
        self.raw.clear();
        self.cursor = 0;
        self.opened = false;
        self.in_content = false;
        self.kind = None;
        self.decoded.clear();
        self.shown_len = 0;
    }

    fn advance(&mut self) {
        let bytes = self.raw.as_bytes();
        let skip_ws = |at: &mut usize| {
            while *at < bytes.len() && bytes[*at].is_ascii_whitespace() {
                *at += 1;
            }
        };
        if self.in_content {
            let (chunk, consumed, closed) = decode_json_string_piece(&self.raw[self.cursor..]);
            self.decoded.push_str(&chunk);
            self.cursor += consumed;
            if closed {
                self.in_content = false;
            } else {
                return;
            }
        }
        if !self.opened {
            skip_ws(&mut self.cursor);
            if bytes.get(self.cursor) != Some(&b'{') {
                return;
            }
            self.cursor += 1;
            self.opened = true;
        }
        loop {
            let save = self.cursor;
            skip_ws(&mut self.cursor);
            while bytes.get(self.cursor) == Some(&b',') {
                self.cursor += 1;
                skip_ws(&mut self.cursor);
            }
            if bytes.get(self.cursor) != Some(&b'"') {
                self.cursor = save;
                return;
            }
            let (key, key_len, closed) = decode_json_string_piece(&self.raw[self.cursor + 1..]);
            if !closed {
                self.cursor = save;
                return;
            }
            let mut at = self.cursor + 1 + key_len;
            skip_ws(&mut at);
            if bytes.get(at) != Some(&b':') {
                self.cursor = save;
                return;
            }
            at += 1;
            skip_ws(&mut at);
            let Some(&first) = bytes.get(at) else {
                self.cursor = save;
                return;
            };
            if first == b'"' {
                if key == "content" {
                    self.decoded.clear();
                    self.shown_len = 0;
                    self.cursor = at + 1;
                    let (chunk, consumed, val_closed) = decode_json_string_piece(&self.raw[self.cursor..]);
                    self.decoded.push_str(&chunk);
                    self.cursor += consumed;
                    if !val_closed {
                        self.in_content = true;
                        return;
                    }
                    continue;
                }
                let (value, val_len, val_closed) = decode_json_string_piece(&self.raw[at + 1..]);
                if !val_closed {
                    self.cursor = save;
                    return;
                }
                if key == "kind" {
                    self.kind = Some(value);
                }
                self.cursor = at + 1 + val_len;
                continue;
            }
            // Skip any non-string JSON value (array, object, number, bool, null).
            let mut depth = 0usize;
            while at < bytes.len() {
                match bytes[at] {
                    b'"' => {
                        let (_, len, val_closed) = decode_json_string_piece(&self.raw[at + 1..]);
                        if !val_closed {
                            self.cursor = save;
                            return;
                        }
                        at += 1 + len;
                        continue;
                    }
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' if depth > 0 => depth -= 1,
                    b',' | b'}' if depth == 0 => break,
                    _ => {}
                }
                at += 1;
            }
            if at >= bytes.len() {
                self.cursor = save;
                return;
            }
            self.cursor = at;
        }
    }

    fn push(&mut self, item: &str, delta: &str, on: &mut dyn FnMut(Delta)) {
        if item != self.item {
            self.reset(item);
        }
        self.raw.push_str(delta);
        self.advance();
        if self.kind.as_deref() != Some("final") {
            return;
        }
        if self.decoded.len() > self.shown_len {
            let more = &self.decoded[self.shown_len..];
            if !more.is_empty() {
                on(Delta::Content(more));
                self.shown_len = self.decoded.len();
            }
        }
    }

    /// What of the finished answer was not shown as it came: all of it where nothing was, the rest where what was shown begins it, and nothing where what
    /// was shown is not how it begins (the answer kept is the finished one).
    fn rest<'a>(&self, content: &'a str) -> &'a str {
        if self.shown_len == 0 {
            content
        } else {
            content.strip_prefix(&self.decoded[..self.shown_len]).unwrap_or("")
        }
    }
}

/// The answer in a finished turn's items: the final message, else the last that is not commentary.
fn final_text(turn: &Value) -> Option<String> {
    let items = turn.get("items")?.as_array()?;
    let messages: Vec<&Value> = items.iter().filter(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage")).collect();
    let text = |item: &&Value| item.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
    messages.iter().rev().filter(|item| item.get("phase").and_then(Value::as_str) == Some("final_answer")).find_map(|item| text(item))
        .or_else(|| messages.iter().rev().filter(|item| item.get("phase").and_then(Value::as_str) != Some("commentary")).find_map(|item| text(item)))
}

type StandIn = Box<dyn Fn() -> Command + Send + Sync>;

/// A page of `model/list`, by id, with what the plan marks as its default ahead of the rest.
fn models_of(page: &Value, models: &mut Vec<String>) {
    for item in page.get("data").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = item.get("id").or_else(|| item.get("model")).and_then(Value::as_str) else { continue };
        if models.iter().any(|known| known == id) {
            continue;
        }
        if item.get("isDefault").and_then(Value::as_bool) == Some(true) {
            models.insert(0, id.to_string());
        } else {
            models.push(id.to_string());
        }
    }
}

#[derive(Default)]
pub struct Codex {
    server: Mutex<Option<Server>>,
    stand_in: Option<StandIn>,
    /// Each conversation's anchor, by its id (the first part of a request's): a saved thread with no turn, forked for each of its requests so that they
    /// share its prompt cache key. None where one could not be made: that conversation's requests start threads of their own.
    anchors: Mutex<HashMap<String, Option<String>>>,
}

/// The thread id an app-server's answer gives.
fn thread_id_of(answer: &Value) -> Option<String> {
    answer.pointer("/thread/id").or_else(|| answer.get("threadId")).and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string)
}

impl Codex {
    /// The models this ChatGPT plan offers, as Codex lists them, the default first.
    pub fn models(&self) -> Result<Vec<String>, LlmError> {
        const PAGES: usize = 20;
        let mut slot = self.server.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let cancel = AtomicBool::new(false);
        let server = match &mut *slot {
            Some(server) => server,
            empty => empty.insert(Server::start(self.stand_in.as_ref(), &cancel)?),
        };
        let (mut models, mut cursor): (Vec<String>, Option<String>) = (Vec::new(), None);
        for _ in 0..PAGES {
            let mut params = json!({"includeHidden": false, "limit": 100});
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let answer = match server.request("model/list", params, &cancel, &mut |_| Ok(())) {
                Ok(answer) => answer,
                // (as after a turn: a server that failed here is not asked again)
                Err(error) => {
                    *slot = None;
                    return Err(error);
                }
            };
            models_of(&answer, &mut models);
            cursor = answer.get("nextCursor").and_then(Value::as_str).filter(|cursor| !cursor.is_empty()).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(models)
    }

    /// A saved thread with no turn, for a conversation's requests to be forked from. A thread that has had no turn has no rollout, and a fork needs one:
    /// archiving it writes it, and it is taken out of the archive again (a thread in it cannot be forked). With no turn, Codex's own list leaves it out.
    fn anchor(server: &mut Server, settings: &Value, cancel: &AtomicBool) -> Result<String, LlmError> {
        let mut params = settings.clone();
        params["ephemeral"] = json!(false);
        let anchor = thread_id_of(&server.request("thread/start", params, cancel, &mut |_| Ok(()))?).ok_or_else(|| LlmError::Rejected("the Codex app-server returned no thread".into()))?;
        server.request("thread/archive", json!({"threadId": anchor}), cancel, &mut |_| Ok(()))?;
        server.request("thread/unarchive", json!({"threadId": anchor}), cancel, &mut |_| Ok(()))?;
        Ok(anchor)
    }

    /// The thread a request goes in. A conversation's is an ephemeral fork of its anchor: Codex keys the prompt cache by the thread's session, which a fork
    /// takes from its parent, so each request reuses what the one before sent. A new ephemeral thread for each, as before, reused none of it (0% of
    /// 37,703 tokens at the ninth request of a real conversation; 99.7% by a fork). An anchor that is gone (its history deleted) is made again, once; a
    /// request with no conversation, or one whose anchor cannot be made, starts a thread of its own.
    fn thread_for(server: &mut Server, request: &Request, anchors: &Mutex<HashMap<String, Option<String>>>, cancel: &AtomicBool) -> Result<String, LlmError> {
        let folder = std::env::temp_dir().join("dogmind-app-codex");
        std::fs::create_dir_all(&folder).map_err(|error| LlmError::Transient(format!("{}: {error}", folder.display())))?;
        let settings = json!({"model": request.model, "cwd": folder, "sandbox": "read-only", "approvalPolicy": "never", "baseInstructions": INSTRUCTIONS});
        if let Some(conversation) = request.request_id.and_then(|id| id.split('/').next()).filter(|id| !id.is_empty()) {
            let anchors_now = |anchors: &Mutex<HashMap<String, Option<String>>>| anchors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(conversation).cloned();
            for _ in 0..2 {
                let anchor = match anchors_now(anchors) {
                    Some(Some(anchor)) => anchor,
                    Some(None) => break,
                    None => {
                        let made = match Codex::anchor(server, &settings, cancel) {
                            Ok(anchor) => Some(anchor),
                            Err(LlmError::Rejected(_)) => None,
                            Err(other) => return Err(other),
                        };
                        anchors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(conversation.to_string(), made.clone());
                        let Some(made) = made else { break };
                        made
                    }
                };
                let mut params = settings.clone();
                params["threadId"] = json!(anchor);
                params["ephemeral"] = json!(true);
                params["excludeTurns"] = json!(true);
                match server.request("thread/fork", params, cancel, &mut |_| Ok(())) {
                    Ok(forked) => {
                        if let Some(thread) = thread_id_of(&forked) {
                            return Ok(thread);
                        }
                    }
                    Err(LlmError::Rejected(_)) => {}
                    Err(other) => return Err(other),
                }
                anchors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(conversation);
            }
        }
        let mut params = settings;
        params["ephemeral"] = json!(true);
        thread_id_of(&server.request("thread/start", params, cancel, &mut |_| Ok(()))?).ok_or_else(|| LlmError::Transient("the Codex app-server returned no thread".into()))
    }

    fn turn(server: &mut Server, request: &Request, anchors: &Mutex<HashMap<String, Option<String>>>, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Result<Completion, LlmError> {
        let thread_id = Codex::thread_for(server, request, anchors, cancel)?;
        let (text, pictures) = transcript(request);
        let mut input = vec![json!({"type": "text", "text": text})];
        input.extend(pictures);
        let mut params = json!({"threadId": thread_id, "input": input, "model": request.model, "outputSchema": output_schema(), "summary": "auto"});
        if let Some(effort) = request.effort.filter(|effort| ["none", "minimal", "low", "medium", "high", "xhigh"].contains(effort)) {
            params["effort"] = json!(effort);
        }
        let mut reasoning = String::new();
        let mut usage = None;
        let mut ended = None;
        let mut answer = AnswerStream::default();
        {
            let mut note = |message: &Value| -> Result<(), LlmError> { observe(message, &thread_id, &mut reasoning, &mut usage, &mut ended, &mut answer, on) };
            server.request("turn/start", params, cancel, &mut note)?;
        }
        while ended.is_none() {
            let message = server.next(cancel, STALL)?;
            observe(&message, &thread_id, &mut reasoning, &mut usage, &mut ended, &mut answer, on)?;
        }
        let turn: Value = ended.unwrap_or(Value::Null);
        if turn.get("status").and_then(Value::as_str) != Some("completed") {
            let reason = turn.pointer("/error/message").and_then(Value::as_str).unwrap_or("the Codex turn did not complete");
            let code = turn.pointer("/error/code").and_then(Value::as_str).unwrap_or("");
            return Err(classify_turn_error(code, reason));
        }
        let text = final_text(&turn).ok_or_else(|| LlmError::Transient("the Codex turn ended with no answer".into()))?;
        let mut completion = completion_of(&text, usage)?;
        completion.reasoning = String::new(); // a summary, not reasoning to send back
        // (what was not shown as it came; the answer kept is the finished one either way)
        let rest = answer.rest(&completion.content);
        if !rest.is_empty() {
            on(Delta::Content(rest));
        }
        Ok(completion)
    }
}

// (the answer's words are shown as they are written, from its message's deltas: they came all at once when the turn ended, and the screen showed
// nothing of them meanwhile)
fn observe(message: &Value, thread: &str, reasoning: &mut String, usage: &mut Option<Usage>, ended: &mut Option<Value>, answer: &mut AnswerStream, on: &mut dyn FnMut(Delta)) -> Result<(), LlmError> {
    let Some(method) = message.get("method").and_then(Value::as_str) else { return Ok(()) };
    let Some(params) = message.get("params") else { return Ok(()) };
    if params.get("threadId").and_then(Value::as_str) != Some(thread) {
        return Ok(());
    }
    match method {
        "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                reasoning.push_str(delta);
                on(Delta::Reasoning(delta));
            }
        }
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                answer.push(params.get("itemId").and_then(Value::as_str).unwrap_or(""), delta, on);
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(found) = params.get("tokenUsage").and_then(usage_of) {
                *usage = Some(found);
            }
        }
        "turn/completed" => *ended = Some(params.get("turn").cloned().unwrap_or(Value::Null)),
        _ => {}
    }
    Ok(())
}

impl Provider for Codex {
    fn wide_tools(&self) -> bool {
        true
    }

    /// The whole conversation is one input: a tool's picture is as good as the person's.
    fn images_in_tool_results(&self) -> bool {
        true
    }

    /// Cloud Codex turns are billed/rate-limited; never fire unsolicited prefix warm-ups.
    fn idle(&self) -> bool {
        false
    }

    fn warm(&self, _request: &Request, _cancel: &AtomicBool, _on: &mut dyn FnMut(Delta)) -> Result<Completion, LlmError> {
        Err(LlmError::Cancelled)
    }

    fn stream(&self, request: &Request, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Result<Completion, LlmError> {
        let mut slot = self.server.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(Server::start(self.stand_in.as_ref(), cancel)?);
        }
        let server = slot.as_mut().ok_or_else(|| LlmError::Transient("the Codex app-server did not start".into()))?;
        let result = Codex::turn(server, request, &self.anchors, cancel, on);
        // Anything but an answer leaves a server in an unknown state: the next request starts another. A cancelled turn ends here too.
        if result.is_err() {
            *slot = None;
        }
        result
    }
}

fn classify_turn_error(code: &str, reason: &str) -> LlmError {
    let cleaned: String = crate::safety::hide_secrets(reason).chars().take(500).collect();
    let lower = format!("{} {}", code.to_ascii_lowercase(), cleaned.to_ascii_lowercase());
    if lower.contains("context_length_exceeded")
        || lower.contains("context window")
        || lower.contains("maximum context")
        || lower.contains("prompt is too long")
        || lower.contains("token limit")
        || lower.contains("too many tokens")
    {
        return LlmError::Overflow(crate::llm::with_line(crate::llm::CONTEXT_FULL, &cleaned));
    }
    if lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("429")
        || lower.contains("overloaded")
        || lower.contains("temporarily unavailable")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("server_error")
        || lower.contains("internal error")
        || lower.contains("connection reset")
        || lower.contains("try again")
    {
        return LlmError::Transient(crate::llm::with_line(crate::llm::SERVER_BUSY, &cleaned));
    }
    LlmError::Rejected(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This test program again, as the app-server of a plan with three models over two pages. It is what the tests below talk to; no Codex CLI and no account is involved.
    #[test]
    #[ignore = "started by the tests below, in place of the Codex CLI"]
    fn stand_in_app_server() {
        let mut out = std::io::stdout();
        // (the test harness has left its own words on this line)
        writeln!(out).unwrap();
        // Saved threads, as Codex keeps them: (has a rollout, is archived). One with no turn has its rollout written when it is archived, and only one with a
        // rollout and out of the archive can be forked. A model named "gpt-old" is of an app-server that does not know the archive.
        let (mut saved, mut old): (HashMap<String, (bool, bool)>, Vec<String>) = (HashMap::new(), Vec::new());
        for line in BufReader::new(std::io::stdin()).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            let (id, method) = (message["id"].clone(), message["method"].as_str().unwrap_or("").to_string());
            let (params, model) = (&message["params"], message["params"]["model"].as_str().unwrap_or("").to_string());
            let thread = params["threadId"].as_str().unwrap_or("").to_string();
            let unknown = json!({"code": -32601, "message": format!("unknown method {method}")});
            let refused = |message: String| Err(json!({"code": -32600, "message": message}));
            let answer: Result<Value, Value> = match method.as_str() {
                "model/list" if params.get("cursor").is_some() => Ok(json!({"data": [{"id": "gpt-chosen", "model": "gpt-chosen"}]})),
                "model/list" => Ok(json!({"data": [{"id": "gpt-first"}, {"id": "gpt-default", "isDefault": true}], "nextCursor": "more"})),
                "thread/start" if params["ephemeral"] == json!(false) => {
                    let anchor = format!("anchor-{}", saved.len() + 1);
                    saved.insert(anchor.clone(), (false, false));
                    if model == "gpt-old" {
                        old.push(anchor.clone());
                    }
                    Ok(json!({"thread": {"id": anchor}}))
                }
                "thread/start" => Ok(json!({"thread": {"id": format!("thread-{model}")}})),
                "thread/archive" | "thread/unarchive" if old.contains(&thread) => Err(unknown.clone()),
                "thread/archive" => match saved.get_mut(&thread) {
                    Some(state) => {
                        *state = (true, true);
                        Ok(json!({}))
                    }
                    None => refused(format!("no thread {thread}")),
                },
                "thread/unarchive" => match saved.get_mut(&thread) {
                    Some(state) => {
                        state.1 = false;
                        Ok(json!({"thread": {"id": thread}}))
                    }
                    None => refused(format!("no thread {thread}")),
                },
                "thread/fork" => match saved.get(&thread) {
                    Some((true, false)) if params["ephemeral"] == json!(true) => Ok(json!({"thread": {"id": format!("fork-of-{thread}")}})),
                    Some((_, true)) => refused(format!("session {thread} is archived")),
                    _ => refused(format!("no rollout found for thread id {thread}")),
                },
                "initialize" | "turn/start" => Ok(json!({})),
                _ if id.is_null() => continue,
                _ => Err(unknown),
            };
            let reply = match answer {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
            };
            writeln!(out, "{reply}").unwrap();
            if method == "turn/start" {
                // What the conversation asks for is what it does: a search of the web of its own, or an ordinary message of the model's.
                let asked = message["params"]["input"][0]["text"].as_str().unwrap_or("");
                for (marker, kind) in [("search the web", "webSearch"), ("say it plainly", "agentMessage")] {
                    if asked.contains(marker) {
                        let item = json!({"type": kind, "id": "item-1"});
                        writeln!(out, "{}", json!({"jsonrpc": "2.0", "method": "item/started", "params": {"threadId": message["params"]["threadId"], "item": item}})).unwrap();
                    }
                }
                // What it answers is the model it was asked for, by the thread and by the turn.
                let said = format!("{} {}", message["params"]["threadId"].as_str().unwrap_or(""), message["params"]["model"].as_str().unwrap_or(""));
                let final_text = json!({"kind": "final", "content": said, "tool_calls": []}).to_string();
                // (written as Codex writes it, in pieces, after a commentary of plain words where the conversation asks for one)
                let delta = |item: &str, piece: String| json!({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"threadId": message["params"]["threadId"], "itemId": item, "delta": piece}});
                if asked.contains("comment first") {
                    writeln!(out, "{}", delta("msg-0", "Looking at it first.".to_string())).unwrap();
                }
                for piece in final_text.chars().collect::<Vec<char>>().chunks(5) {
                    writeln!(out, "{}", delta("msg-1", piece.iter().collect())).unwrap();
                }
                let turn = json!({"status": "completed", "items": [{"type": "agentMessage", "phase": "final_answer", "text": final_text}]});
                writeln!(out, "{}", json!({"jsonrpc": "2.0", "method": "turn/completed", "params": {"threadId": message["params"]["threadId"], "turn": turn}})).unwrap();
            }
            out.flush().unwrap();
        }
    }

    fn stood_in() -> Codex {
        let stand_in: StandIn = Box::new(|| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["codex::tests::stand_in_app_server", "--exact", "--ignored", "--nocapture", "--test-threads=1"]);
            command
        });
        Codex { stand_in: Some(stand_in), ..Codex::default() }
    }

    #[test]
    fn the_models_are_the_plans_own_list_all_of_it_with_its_default_first() {
        assert_eq!(stood_in().models().unwrap(), ["gpt-default", "gpt-first", "gpt-chosen"]);
    }

    #[test]
    fn the_model_chosen_is_the_one_the_request_asks_for() {
        let codex = stood_in();
        let messages = [crate::message::Message::text("user", "hi")];
        let request = Request { model: "gpt-chosen", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        let answer = codex.stream(&request, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(answer.content, "thread-gpt-chosen gpt-chosen");
    }

    /// A conversation's requests are forks of its one saved thread with no turn, so that Codex gives them one prompt cache key; another conversation has
    /// its own; a request of no conversation starts a thread of its own. An anchor that is gone is made again; where none can be made (an app-server that
    /// does not know the archive), the conversation's requests start threads of their own, and it is not tried again.
    #[test]
    fn a_conversations_requests_are_forks_of_its_one_anchor() {
        let codex = stood_in();
        let messages = [crate::message::Message::text("user", "hi")];
        let ask = |model: &str, id: Option<&str>| {
            let request = Request { model, messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: id };
            codex.stream(&request, &AtomicBool::new(false), &mut |_| {}).unwrap().content
        };
        assert_eq!(ask("gpt-chosen", Some("talk/1")), "fork-of-anchor-1 gpt-chosen");
        assert_eq!(ask("gpt-chosen", Some("talk/2")), "fork-of-anchor-1 gpt-chosen");
        assert_eq!(ask("gpt-first", Some("talk/3")), "fork-of-anchor-1 gpt-first", "the model is the request's");
        assert_eq!(ask("gpt-chosen", Some("other/1")), "fork-of-anchor-2 gpt-chosen");
        assert_eq!(ask("gpt-chosen", None), "thread-gpt-chosen gpt-chosen");
        // (its history deleted in Codex)
        codex.anchors.lock().unwrap().insert("talk".into(), Some("anchor-gone".into()));
        assert_eq!(ask("gpt-chosen", Some("talk/4")), "fork-of-anchor-3 gpt-chosen");
        assert_eq!(ask("gpt-chosen", Some("talk/5")), "fork-of-anchor-3 gpt-chosen");
        // (an app-server of before the archive: the anchor it started is never used, and no other is made)
        assert_eq!(ask("gpt-old", Some("old/1")), "thread-gpt-old gpt-old");
        assert_eq!(ask("gpt-old", Some("old/2")), "thread-gpt-old gpt-old");
        assert_eq!(codex.anchors.lock().unwrap().get("old"), Some(&None));
    }

    /// The answer's words are shown as they are written, in the pieces they come in, each once; a commentary of plain words before them shows nothing.
    #[test]
    fn the_answers_words_are_shown_as_they_are_written() {
        let codex = stood_in();
        let messages = [crate::message::Message::text("user", "comment first, then answer")];
        let request = Request { model: "gpt-chosen", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        let mut shown: Vec<String> = Vec::new();
        let answer = codex.stream(&request, &AtomicBool::new(false), &mut |delta| {
            if let Delta::Content(text) = delta {
                shown.push(text.to_string());
            }
        }).unwrap();
        assert!(shown.len() > 2, "in pieces as they came: {shown:?}");
        assert_eq!(shown.concat(), answer.content);
        assert!(!shown.concat().contains("Looking at it"), "{shown:?}");
    }

    /// What a structured answer says so far, read as it is written: its kind once whole, its content's words with their escapes undone, and an escape cut in
    /// half left for the rest.
    #[test]
    fn an_answer_being_written_is_read_as_far_as_it_goes() {
        assert_eq!(partial_answer(""), (None, String::new()));
        assert_eq!(partial_answer(r#"{"kind": "fin"#), (None, String::new()));
        assert_eq!(partial_answer(r#"{"kind": "final", "content": "Hello, wor"#), (Some("final".into()), "Hello, wor".into()));
        assert_eq!(partial_answer(r#"{"kind":"final","content":"line\nnext \"quoted\" é 😀 end"#), (Some("final".into()), "line\nnext \"quoted\" é 😀 end".into()));
        assert_eq!(partial_answer(r#"{"kind":"final","content":"cut \"#), (Some("final".into()), "cut ".into()));
        assert_eq!(partial_answer(r#"{"kind":"final","content":"cut \u00"#), (Some("final".into()), "cut ".into()));
        assert_eq!(partial_answer(r#"{"kind":"final","content":"pair \ud83d"#), (Some("final".into()), "pair ".into()));
        // (other fields before it, nested and quoted, are gone past; the kind after the content is read too)
        assert_eq!(partial_answer(r#"{"tool_calls": [{"id": "a", "arguments": "{\"x\": [1, \"]\"]}"}], "content": "after", "kind": "tool_calls"}"#), (Some("tool_calls".into()), "after".into()));
        assert_eq!(partial_answer("Looking at it first."), (None, String::new()), "plain words are no answer");
    }

    #[test]
    fn its_own_tools_and_every_mcp_server_are_off() {
        let args = arguments("model = \"x\"\n[mcp_servers.alpha]\ncommand = \"a\"\n[mcp_servers.alpha.env]\nA = \"1\"\n[mcp_servers.\"b c\"]\ncommand = \"b\"\n");
        assert_eq!(&args[..6], ["app-server", "--stdio", "-c", "mcp_servers={}", "-c", "web_search=\"disabled\""]);
        assert!(args.contains(&"mcp_servers.alpha.enabled=false".to_string()));
        assert!(args.contains(&"mcp_servers.\"b c\".enabled=false".to_string()));
        assert_eq!(args.iter().filter(|arg| arg.contains("alpha")).count(), 1);
        for feature in ["shell_tool", "unified_exec", "plugins"] {
            assert!(args.windows(2).any(|pair| pair[0] == "--disable" && pair[1] == feature), "{feature}");
        }
    }

    /// A turn whose conversation says `asked`, through the stand-in, which answers it with an item of the kind the words name.
    fn answer_to(asked: &str) -> Result<Completion, LlmError> {
        let messages = [crate::message::Message::text("user", asked)];
        let request = Request { model: "gpt-chosen", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        stood_in().stream(&request, &AtomicBool::new(false), &mut |_| {})
    }

    #[test]
    fn a_search_of_the_web_by_the_app_server_ends_the_turn_and_an_ordinary_message_does_not() {
        let LlmError::Rejected(why) = answer_to("please search the web for it").unwrap_err() else { panic!("a refusal") };
        assert!(why.contains("searched the web") && why.contains("webSearch"), "{why}");
        assert!(answer_to("say it plainly").is_ok());
        assert!(answer_to("hello").is_ok());
    }

    #[test]
    fn items_are_refused_by_their_kind_whatever_the_method_and_the_spelling() {
        let item = |method: &str, item: Value| json!({"method": method, "params": {"threadId": "t", "item": item}});
        for web in [json!({"type": "webSearch"}), json!({"type": "web_search_call"}), json!({"kind": "WebSearch"}), json!({"type": "web-search"})] {
            let why = refusal(&item("item/started", web.clone())).unwrap_or_default();
            assert!(why.contains("searched the web"), "{web}: {why}");
            assert!(refusal(&item("item/completed", web)).is_some());
        }
        for other in [json!({"type": "commandExecution"}), json!({"type": "mcpToolCall"}), json!({"type": "imageGeneration"}), json!({"kind": "somethingNew"})] {
            assert!(refusal(&item("item/started", other.clone())).is_some_and(|why| why.contains("an item of its own")), "{other}");
        }
        for fine in [json!({"type": "agentMessage"}), json!({"type": "reasoning"}), json!({"type": "userMessage"}), json!({"type": "plan"}), json!({"kind": "agent_message"}), json!({"id": "no kind"})] {
            assert!(refusal(&item("item/started", fine.clone())).is_none(), "{fine}");
        }
        // (a finished turn lists its items too)
        let turn = |items: Value| json!({"method": "turn/completed", "params": {"threadId": "t", "turn": {"status": "completed", "items": items}}});
        assert!(refusal(&turn(json!([{"type": "agentMessage", "phase": "final_answer", "text": "{}"}, {"type": "reasoning"}]))).is_none());
        assert!(refusal(&turn(json!([{"type": "agentMessage", "text": "{}"}, {"type": "webSearch"}]))).is_some());
    }

    #[test]
    fn a_server_that_asks_to_run_anything_is_refused() {
        assert!(refusal(&json!({"id": 7, "method": "item/commandExecution/requestApproval", "params": {}})).is_some());
        assert!(refusal(&json!({"method": "item/fileChange/outputDelta", "params": {}})).is_some());
        assert!(refusal(&json!({"method": "item/agentMessage/delta", "params": {}})).is_none());
        assert!(refusal(&json!({"id": 7, "result": {}})).is_none());
    }

    #[test]
    fn a_structured_answer_becomes_a_completion() {
        let done = completion_of(r#"{"kind":"final","content":"hello","tool_calls":[]}"#, None).unwrap();
        assert_eq!((done.content.as_str(), done.finish.as_str(), done.tool_calls.len()), ("hello", "stop", 0));
        let calls = completion_of(r#"{"kind":"tool_calls","content":"","tool_calls":[{"id":"","name":"read_file","arguments":"{\"path\":\"a\"}"}]}"#, None).unwrap();
        assert_eq!(calls.finish, "tool_calls");
        assert_eq!(calls.tool_calls[0].id, "codex-0");
        assert_eq!(calls.tool_calls[0].function.arguments, "{\"path\":\"a\"}");
        assert!(completion_of("not json", None).is_err());
        assert!(completion_of(r#"{"kind":"tool_calls","content":"","tool_calls":[]}"#, None).is_err());
    }

    fn ids_and_arguments_of(text: &str) -> Vec<(String, String)> {
        completion_of(text, None).unwrap().tool_calls.into_iter().map(|call| (call.id, call.function.arguments)).collect()
    }

    #[test]
    fn two_calls_of_one_answer_never_share_an_id() {
        let answer = |ids: &[&str]| {
            let calls: Vec<Value> = ids.iter().map(|id| json!({"id": id, "name": "read_file", "arguments": "{}"})).collect();
            json!({"kind": "tool_calls", "content": "", "tool_calls": calls}).to_string()
        };
        // (the model's own ids are kept as they are)
        let ids = |list: &[&str]| ids_and_arguments_of(&answer(list)).into_iter().map(|(id, _)| id).collect::<Vec<String>>();
        assert_eq!(ids(&["a", "b"]), ["a", "b"]);
        // (the second of two the same is given another, and so is one with none)
        assert_eq!(ids(&["a", "a"]), ["a", "codex-1"]);
        assert_eq!(ids(&["", ""]), ["codex-0", "codex-1"]);
        assert_eq!(ids(&["", "codex-0"]), ["codex-0-2", "codex-0"], "an id the model gave is kept, and a made-up one does not take it");
        assert_eq!(ids(&["a", "a", "a", "codex-1"]), ["a", "codex-1-2", "codex-2", "codex-1"], "and the same for a later call's own");
        let all = ids(&["x", "x", "", "x", "codex-3"]);
        let mut unique = all.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), all.len(), "{all:?}");
    }

    #[test]
    fn arguments_that_are_an_object_are_its_text_and_anything_else_that_is_not_a_string_is_refused() {
        let with = |arguments: Value| json!({"kind": "tool_calls", "content": "", "tool_calls": [{"id": "a", "name": "read_file", "arguments": arguments}]}).to_string();
        assert_eq!(ids_and_arguments_of(&with(json!("{\"path\":\"a\"}"))), [("a".to_string(), "{\"path\":\"a\"}".to_string())]);
        let object = ids_and_arguments_of(&with(json!({"path": "a", "limit": 3})));
        assert_eq!(serde_json::from_str::<Value>(&object[0].1).unwrap(), json!({"path": "a", "limit": 3}), "a model that sent an object gets a call with its arguments");
        for not_arguments in [json!(3), json!([1]), json!(null), json!(true)] {
            let Err(LlmError::Transient(why)) = completion_of(&with(not_arguments.clone()), None) else { panic!("{not_arguments} is refused") };
            assert!(why.contains("read_file") && why.contains("not a JSON object"), "{why}");
        }
        // (and none at all)
        let none = json!({"kind": "tool_calls", "content": "", "tool_calls": [{"id": "a", "name": "list_files"}]}).to_string();
        assert!(matches!(completion_of(&none, None), Err(LlmError::Transient(_))));
    }

    #[test]
    fn the_answer_is_the_final_message_not_the_commentary() {
        let turn = json!({"items": [{"type": "agentMessage", "phase": "commentary", "text": "working"}, {"type": "agentMessage", "phase": "final_answer", "text": "{}"}, {"type": "reasoning", "text": "x"}]});
        assert_eq!(final_text(&turn).unwrap(), "{}");
        let plain = json!({"items": [{"type": "agentMessage", "phase": "commentary", "text": "working"}, {"type": "agentMessage", "text": "old style"}]});
        assert_eq!(final_text(&plain).unwrap(), "old style");
        assert!(final_text(&json!({"items": [{"type": "agentMessage", "phase": "commentary", "text": "x"}]})).is_none());
    }

    #[test]
    fn usage_comes_with_the_context() {
        let usage = usage_of(&json!({"last": {"inputTokens": 10, "cachedInputTokens": 4, "outputTokens": 2}, "modelContextWindow": 1000})).unwrap();
        assert_eq!((usage.prompt, usage.cached, usage.completion, usage.window), (10, Some(4), 2, Some(1000)));
    }

    /// The app's facts and notes go to Codex in the role `app`, and the person's words as the user's: whose a message is rests on its role.
    #[test]
    fn the_apps_own_messages_go_to_codex_in_a_role_of_their_own() {
        let facts = format!("{} The time: 03:00.", crate::prompt::APP_FACTS);
        let messages = [crate::message::Message::text("user", "make a page"), crate::message::Message::text("user", &facts)];
        let request = Request { model: "m", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        let (text, _) = transcript(&request);
        let sent: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(sent["messages"][0]["role"], "user");
        assert_eq!(sent["messages"][1]["role"], "app");
        assert!(sent["instruction"].as_str().unwrap().starts_with("A message whose role is app is from Dogmind itself"));
    }

    #[test]
    fn the_transcript_leaves_out_the_reasoning() {
        let message = crate::message::Message { role: "assistant".into(), content: Some("a".into()), reasoning_content: Some("secret".into()), ..Default::default() };
        let messages = [message];
        let text = payload(&Request { model: "m", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None });
        assert!(!text.contains("secret") && text.contains("dogmind_tools"));
    }

    #[test]
    fn a_picture_goes_beside_the_transcript_and_is_named_in_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let bytes = crate::images::tests::encoded(8, 8, image::ImageFormat::Png);
        let kept = crate::images::save(&session, &crate::images::attach_bytes("a", bytes.clone()).unwrap(), crate::images::ImageLimit::WIDE).unwrap();
        let messages = [crate::message::Message { images: vec![kept], ..crate::message::Message::text("user", "what") }];
        let folder = crate::images::folder_of(&session);
        let (text, pictures) = transcript(&Request { model: "m", messages: &messages, tools: None, effort: None, images: Some(&folder), japanese_letters: false, request_id: None });
        assert_eq!(pictures, [json!({"type": "image", "url": format!("data:image/png;base64,{}", crate::images::base64(&bytes))})]);
        assert!(text.contains("\"attached_images\":[1]") && !text.contains("media_type") && !text.contains("base64"), "{text}");
    }

    #[test]
    fn codex_never_runs_prefix_warmups() {
        let client = Codex::default();
        assert!(!client.idle());
        let messages = [crate::message::Message::text("user", ".")];
        let request = Request { model: "m", messages: &messages, tools: None, effort: None, images: None, japanese_letters: false, request_id: None };
        assert!(matches!(client.warm(&request, &AtomicBool::new(false), &mut |_| {}), Err(LlmError::Cancelled)));
    }

    #[test]
    fn codex_turn_errors_distinguish_overflow_transient_and_rejected() {
        assert!(matches!(classify_turn_error("context_length_exceeded", "Your input exceeds the context window"), LlmError::Overflow(_)));
        assert!(matches!(classify_turn_error("", "Rate limit reached (429), please try again"), LlmError::Transient(_)));
        assert!(matches!(classify_turn_error("server_error", "503 Service Unavailable"), LlmError::Transient(_)));
        assert!(matches!(classify_turn_error("auth_error", "Invalid session token"), LlmError::Rejected(_)));
    }

    #[test]
    fn partial_answer_lone_high_surrogate_does_not_eat_following_text() {
        let (kind, content) = partial_answer(r#"{"kind":"final","content":"a\uD83Dabcdef"}"#);
        assert_eq!(kind.as_deref(), Some("final"));
        assert_eq!(content, "aabcdef");
        let (kind, content) = partial_answer(r#"{"kind":"final","content":"ok\uD83D\uDE00!"}"#);
        assert_eq!(kind.as_deref(), Some("final"));
        assert_eq!(content, "ok😀!");
    }
}
