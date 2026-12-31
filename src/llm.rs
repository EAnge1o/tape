//! LLM-layer awareness: recognize model API calls inside HTTP traffic and
//! normalize them so two runs can be diffed by meaning, not by volatile ids.
//!
//! Recognized endpoints (POST only):
//!
//! * OpenAI-compatible `…/chat/completions`, `…/completions`  (OpenAI, DeepSeek, vLLM, …)
//! * OpenAI Responses API `…/responses`
//! * Anthropic `…/messages`
//! * Gemini `…:generateContent` / `…:streamGenerateContent`
//! * Ollama `/api/chat`, `/api/generate`
//!
//! The normalized output is `{text, tool_calls?, stop_reason?}` — message ids,
//! timestamps and request ids are dropped, so identical answers compare equal
//! across recordings. The raw HTTP exchange is kept alongside for byte-faithful
//! replay (including SSE streams).

use crate::model::*;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Gemini,
    Ollama,
}

/// Recognize an LLM API call from its HTTP method + path.
pub fn classify(method: &str, path: &str) -> Option<Provider> {
    if !method.eq_ignore_ascii_case("POST") {
        return None;
    }
    let p = path.trim_end_matches('/');
    if p.ends_with("/chat/completions") || p.ends_with("/completions") {
        Some(Provider::OpenAiChat)
    } else if p.ends_with("/messages") {
        Some(Provider::Anthropic)
    } else if p.ends_with("/responses") {
        Some(Provider::OpenAiResponses)
    } else if p.ends_with(":generateContent") || p.ends_with(":streamGenerateContent") {
        Some(Provider::Gemini)
    } else if p == "/api/chat" || p == "/api/generate" {
        Some(Provider::Ollama)
    } else {
        None
    }
}

/// Case-insensitive header lookup over the stored (lower-cased) header map.
pub fn header_get<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    headers.get(name)
}

// ---------------------------------------------------------------------------
// Body encoding (mocktape-style: json / text / base64 / none)
// ---------------------------------------------------------------------------

fn is_probably_text(text: &str) -> bool {
    if text.contains('\0') {
        return false;
    }
    let total = text.chars().count().max(1);
    let control = text
        .chars()
        .filter(|c| {
            let code = *c as u32;
            code < 9 || (code > 13 && code < 32)
        })
        .count();
    control * 20 <= total // <= 5%
}

/// Encode a raw body so cassettes stay readable.
pub fn encode_body(raw: &[u8], content_type: &str) -> (Option<Value>, String) {
    if raw.is_empty() {
        return (None, "none".to_string());
    }
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("json") {
        if let Ok(v) = serde_json::from_slice::<Value>(raw) {
            return (Some(v), "json".to_string());
        }
    }
    if ct.starts_with("text/")
        || ct.contains("xml")
        || ct.contains("yaml")
        || ct.contains("javascript")
        || ct.contains("event-stream")
        || ct.contains("ndjson")
    {
        return (
            Some(Value::String(String::from_utf8_lossy(raw).to_string())),
            "text".to_string(),
        );
    }
    match std::str::from_utf8(raw) {
        Ok(text) if is_probably_text(text) => {
            (Some(Value::String(text.to_string())), "text".to_string())
        }
        _ => (
            Some(Value::String(
                base64::engine::general_purpose::STANDARD.encode(raw),
            )),
            "base64".to_string(),
        ),
    }
}

/// Decode a stored body back into bytes for replay.
pub fn decode_body(body: &Option<Value>, encoding: &str) -> Vec<u8> {
    let Some(v) = body else {
        return Vec::new();
    };
    if v.is_null() {
        return Vec::new();
    }
    match encoding {
        "none" => Vec::new(),
        "json" => match v {
            Value::String(s) => s.as_bytes().to_vec(),
            other => serde_json::to_vec(other).unwrap_or_default(),
        },
        "text" => match v {
            Value::String(s) => s.as_bytes().to_vec(),
            other => serde_json::to_string(other)
                .unwrap_or_default()
                .into_bytes(),
        },
        "base64" => {
            let s = v.as_str().unwrap_or("");
            base64::engine::general_purpose::STANDARD
                .decode(s)
                .unwrap_or_default()
        }
        _ => match v {
            Value::String(s) => s.as_bytes().to_vec(),
            other => serde_json::to_vec(other).unwrap_or_default(),
        },
    }
}

// ---------------------------------------------------------------------------
// Normalized model output
// ---------------------------------------------------------------------------

#[derive(Default)]
struct NormOut {
    text: String,
    tool_calls: Vec<Value>,
    stop_reason: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

fn usage_pair(v: &Value, in_keys: &[&str], out_keys: &[&str]) -> (Option<u64>, Option<u64>) {
    let find = |keys: &[&str]| -> Option<u64> {
        for k in keys {
            if let Some(n) = v.get(*k).and_then(|x| x.as_u64()) {
                return Some(n);
            }
        }
        None
    };
    (find(in_keys), find(out_keys))
}

fn parse_arguments(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!(s)),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn content_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for p in parts {
                if let Some(s) = p.as_str() {
                    out.push_str(s);
                } else if let Some(s) = p.get("text").and_then(|t| t.as_str()) {
                    out.push_str(s);
                } else if let Some(s) = p.get("content").and_then(|t| t.as_str()) {
                    out.push_str(s);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn extract_openai_chat(v: &Value) -> NormOut {
    let mut out = NormOut::default();
    if let Some(choice) = v.get("choices").and_then(|c| c.get(0)) {
        out.stop_reason = choice
            .get("finish_reason")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        if let Some(msg) = choice.get("message") {
            out.text = content_text(msg.get("content"));
            if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    let f = tc.get("function").cloned().unwrap_or(Value::Null);
                    out.tool_calls.push(json!({
                        "name": f.get("name").cloned().unwrap_or(Value::Null),
                        "arguments": parse_arguments(f.get("arguments")),
                    }));
                }
            }
        } else if let Some(text) = choice.get("text").and_then(|t| t.as_str()) {
            out.text = text.to_string();
        }
    }
    if let Some(u) = v.get("usage") {
        let (i, o) = usage_pair(
            u,
            &["prompt_tokens", "input_tokens"],
            &["completion_tokens", "output_tokens"],
        );
        out.input_tokens = i;
        out.output_tokens = o;
    }
    out
}

fn extract_anthropic(v: &Value) -> NormOut {
    let mut out = NormOut::default();
    if let Some(items) = v.get("content").and_then(|c| c.as_array()) {
        for it in items {
            match it.get("type").and_then(|t| t.as_str()) {
                Some("text") => out
                    .text
                    .push_str(it.get("text").and_then(|t| t.as_str()).unwrap_or("")),
                Some("tool_use") => out.tool_calls.push(json!({
                    "name": it.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": it.get("input").cloned().unwrap_or(Value::Null),
                })),
                _ => {}
            }
        }
    }
    out.stop_reason = v
        .get("stop_reason")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    if let Some(u) = v.get("usage") {
        let (i, o) = usage_pair(u, &["input_tokens"], &["output_tokens"]);
        out.input_tokens = i;
        out.output_tokens = o;
    }
    out
}

fn extract_responses(v: &Value) -> NormOut {
    let mut out = NormOut::default();
    if let Some(items) = v.get("output").and_then(|c| c.as_array()) {
        for it in items {
            match it.get("type").and_then(|t| t.as_str()) {
                Some("message") => out.text.push_str(&content_text(it.get("content"))),
                Some("function_call") => out.tool_calls.push(json!({
                    "name": it.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": parse_arguments(it.get("arguments")),
                })),
                _ => {}
            }
        }
    }
    out.stop_reason = v
        .get("status")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            v.get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
        });
    if let Some(u) = v.get("usage") {
        let (i, o) = usage_pair(u, &["input_tokens"], &["output_tokens"]);
        out.input_tokens = i;
        out.output_tokens = o;
    }
    out
}

fn extract_gemini(v: &Value) -> NormOut {
    let mut out = NormOut::default();
    if let Some(cand) = v.get("candidates").and_then(|c| c.get(0)) {
        out.stop_reason = cand
            .get("finishReason")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        if let Some(parts) = cand
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
        {
            for part in parts {
                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                    out.text.push_str(t);
                }
                if let Some(fc) = part.get("functionCall") {
                    out.tool_calls.push(json!({
                        "name": fc.get("name").cloned().unwrap_or(Value::Null),
                        "arguments": fc.get("args").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    if let Some(u) = v.get("usageMetadata") {
        out.input_tokens = u.get("promptTokenCount").and_then(|x| x.as_u64());
        out.output_tokens = u.get("candidatesTokenCount").and_then(|x| x.as_u64());
    }
    out
}

fn extract_ollama(v: &Value) -> NormOut {
    let mut out = NormOut::default();
    if let Some(msg) = v.get("message").or_else(|| v.get("response").map(|_| v)) {
        if let Some(t) = msg.get("content").and_then(|c| c.as_str()) {
            out.text.push_str(t);
        } else if let Some(t) = v.get("response").and_then(|c| c.as_str()) {
            out.text.push_str(t);
        }
        if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                let f = tc.get("function").cloned().unwrap_or(Value::Null);
                out.tool_calls.push(json!({
                    "name": f.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": parse_arguments(f.get("arguments")),
                }));
            }
        }
    }
    out.stop_reason = v
        .get("done_reason")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    out.input_tokens = v.get("prompt_eval_count").and_then(|x| x.as_u64());
    out.output_tokens = v.get("eval_count").and_then(|x| x.as_u64());
    out
}

fn extract_json(provider: Provider, v: &Value) -> NormOut {
    match provider {
        Provider::OpenAiChat => extract_openai_chat(v),
        Provider::OpenAiResponses => extract_responses(v),
        Provider::Anthropic => extract_anthropic(v),
        Provider::Gemini => extract_gemini(v),
        Provider::Ollama => extract_ollama(v),
    }
}

// ---------------------------------------------------------------------------
// Streaming (SSE / NDJSON) accumulation
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ToolAcc {
    name: String,
    args: String,
}

#[derive(Default)]
struct SseAcc {
    text: String,
    tools: Vec<ToolAcc>,
    stop_reason: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl SseAcc {
    fn tool(&mut self, idx: usize) -> &mut ToolAcc {
        if self.tools.len() <= idx {
            self.tools.resize_with(idx + 1, ToolAcc::default);
        }
        &mut self.tools[idx]
    }

    fn finish(self) -> NormOut {
        let mut out = NormOut {
            text: self.text,
            stop_reason: self.stop_reason,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            ..Default::default()
        };
        for t in self.tools.into_iter() {
            if t.name.is_empty() && t.args.is_empty() {
                continue;
            }
            out.tool_calls.push(json!({
                "name": t.name,
                "arguments": parse_arguments(Some(&Value::String(t.args.clone()))),
            }));
        }
        out
    }
}

fn sse_feed_anthropic(acc: &mut SseAcc, v: &Value) {
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        "message_start" => {
            if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                if let Some(n) = u.get("input_tokens").and_then(|x| x.as_u64()) {
                    acc.input_tokens = Some(n);
                }
                if let Some(n) = u.get("output_tokens").and_then(|x| x.as_u64()) {
                    acc.output_tokens = Some(n);
                }
            }
        }
        "content_block_start" => {
            let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            if let Some(cb) = v.get("content_block") {
                if cb.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    let name = cb
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let t = acc.tool(idx);
                    t.name = name;
                    if let Some(inp) = cb.get("input") {
                        if !inp.is_null() && inp.as_object().map(|o| !o.is_empty()).unwrap_or(true)
                        {
                            t.args = serde_json::to_string(inp).unwrap_or_default();
                        }
                    }
                }
            }
        }
        "content_block_delta" => {
            let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            if let Some(d) = v.get("delta") {
                match d.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = d.get("text").and_then(|t| t.as_str()) {
                            acc.text.push_str(t);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(p) = d.get("partial_json").and_then(|t| t.as_str()) {
                            acc.tool(idx).args.push_str(p);
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_delta" => {
            if let Some(d) = v.get("delta") {
                if let Some(sr) = d.get("stop_reason").and_then(|s| s.as_str()) {
                    acc.stop_reason = Some(sr.to_string());
                }
            }
            if let Some(u) = v.get("usage") {
                if let Some(n) = u.get("output_tokens").and_then(|x| x.as_u64()) {
                    acc.output_tokens = Some(n);
                }
            }
        }
        _ => {}
    }
}

fn sse_feed_openai_chat(acc: &mut SseAcc, v: &Value) {
    if let Some(u) = v.get("usage") {
        if !u.is_null() {
            let (i, o) = usage_pair(
                u,
                &["prompt_tokens", "input_tokens"],
                &["completion_tokens", "output_tokens"],
            );
            if i.is_some() {
                acc.input_tokens = i;
            }
            if o.is_some() {
                acc.output_tokens = o;
            }
        }
    }
    let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
        return;
    };
    for ch in choices {
        if let Some(sr) = ch.get("finish_reason").and_then(|s| s.as_str()) {
            acc.stop_reason = Some(sr.to_string());
        }
        let Some(delta) = ch.get("delta") else {
            continue;
        };
        if let Some(Value::String(t)) = delta.get("content") {
            acc.text.push_str(t);
        } else if let Some(parts) = delta.get("content").and_then(|c| c.as_array()) {
            acc.text
                .push_str(&content_text(Some(&Value::Array(parts.clone()))));
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                let t = acc.tool(idx);
                if let Some(f) = tc.get("function") {
                    if let Some(name) = f.get("name").and_then(|n| n.as_str()) {
                        if !name.is_empty() {
                            t.name = name.to_string();
                        }
                    }
                    if let Some(a) = f.get("arguments").and_then(|a| a.as_str()) {
                        t.args.push_str(a);
                    }
                }
            }
        }
    }
}

fn sse_feed_responses(acc: &mut SseAcc, v: &Value) {
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "response.output_text.delta" => {
            if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                acc.text.push_str(d);
            }
        }
        "response.output_item.added" => {
            if let Some(item) = v.get("item") {
                if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                    let idx = v.get("output_index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    let t = acc.tool(idx);
                    t.name = item
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                }
            }
        }
        "response.function_call_arguments.delta" => {
            let idx = v.get("output_index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                acc.tool(idx).args.push_str(d);
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(resp) = v.get("response") {
                if let Some(u) = resp.get("usage") {
                    let (i, o) = usage_pair(u, &["input_tokens"], &["output_tokens"]);
                    acc.input_tokens = i;
                    acc.output_tokens = o;
                }
                if let Some(st) = resp.get("status").and_then(|s| s.as_str()) {
                    acc.stop_reason = Some(st.to_string());
                }
            }
        }
        _ => {}
    }
}

fn sse_feed_gemini(acc: &mut SseAcc, v: &Value) {
    let o = extract_gemini(v);
    acc.text.push_str(&o.text);
    if o.stop_reason.is_some() {
        acc.stop_reason = o.stop_reason;
    }
    if o.input_tokens.is_some() {
        acc.input_tokens = o.input_tokens;
    }
    if o.output_tokens.is_some() {
        acc.output_tokens = o.output_tokens;
    }
}

fn sse_feed(provider: Provider, acc: &mut SseAcc, v: &Value) {
    match provider {
        Provider::Anthropic => sse_feed_anthropic(acc, v),
        Provider::OpenAiResponses => sse_feed_responses(acc, v),
        Provider::Gemini => sse_feed_gemini(acc, v),
        Provider::OpenAiChat | Provider::Ollama => sse_feed_openai_chat(acc, v),
    }
}

fn extract_sse(provider: Provider, body: &str) -> NormOut {
    let mut acc = SseAcc::default();
    let mut data_buf = String::new();
    let flush = |data: &str, acc: &mut SseAcc| {
        let d = data.trim();
        if d.is_empty() || d == "[DONE]" {
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(d) {
            sse_feed(provider, acc, &v);
        }
    };
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_buf.is_empty() {
                flush(&data_buf, &mut acc);
                data_buf.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(rest.trim_start());
        }
        // event:/id:/retry: lines are ignored — the JSON payload carries the type
    }
    if !data_buf.is_empty() {
        flush(&data_buf, &mut acc);
    }
    acc.finish()
}

fn extract_ollama_ndjson(body: &str) -> NormOut {
    let mut acc = SseAcc::default();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            let o = extract_ollama(&v);
            acc.text.push_str(&o.text);
            acc.tools.extend(o.tool_calls.iter().map(|tc| {
                ToolAcc {
                    name: tc
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string(),
                    args: match tc.get("arguments") {
                        Some(a) if a.is_string() => a.as_str().unwrap_or("").to_string(),
                        Some(a) => serde_json::to_string(a).unwrap_or_default(),
                        None => String::new(),
                    },
                }
            }));
            if o.stop_reason.is_some() {
                acc.stop_reason = o.stop_reason;
            }
            if o.input_tokens.is_some() {
                acc.input_tokens = o.input_tokens;
            }
            if o.output_tokens.is_some() {
                acc.output_tokens = o.output_tokens;
            }
        }
    }
    acc.finish()
}

// ---------------------------------------------------------------------------
// Public normalization entry point
// ---------------------------------------------------------------------------

fn norm_to_output(o: NormOut) -> (Value, Option<Value>) {
    let mut m = Map::new();
    m.insert("text".to_string(), Value::String(o.text));
    if !o.tool_calls.is_empty() {
        m.insert("tool_calls".to_string(), Value::Array(o.tool_calls));
    }
    if let Some(sr) = o.stop_reason {
        m.insert("stop_reason".to_string(), Value::String(sr));
    }
    let usage = match (o.input_tokens, o.output_tokens) {
        (None, None) => None,
        (i, o) => {
            let mut um = Map::new();
            if let Some(i) = i {
                um.insert("input_tokens".into(), json!(i));
            }
            if let Some(o) = o {
                um.insert("output_tokens".into(), json!(o));
            }
            Some(Value::Object(um))
        }
    };
    (Value::Object(m), usage)
}

/// Normalize a model response body into `(output, usage)`.
///
/// `content_type` and `status` come from the HTTP response; `body` is the raw
/// response text (SSE stream included).
pub fn normalize_response(
    provider: Provider,
    status: u16,
    content_type: &str,
    body: &str,
) -> (Value, Option<Value>) {
    if status >= 400 {
        let err_val = serde_json::from_str::<Value>(body)
            .map(|v| match v.get("error") {
                Some(e) => e.clone(),
                None => v,
            })
            .unwrap_or_else(|_| Value::String(truncate(body, 500)));
        return (json!({"status": status, "error": err_val}), None);
    }

    let ct = content_type.to_ascii_lowercase();
    let looks_sse =
        ct.contains("event-stream") || body.starts_with("data:") || body.starts_with("event:");

    let norm = if ct.contains("ndjson") || provider == Provider::Ollama {
        extract_ollama_ndjson(body)
    } else if looks_sse {
        extract_sse(provider, body)
    } else {
        match serde_json::from_str::<Value>(body) {
            Ok(v) => extract_json(provider, &v),
            Err(_) => {
                return (json!({"text": truncate(body, 1000)}), None);
            }
        }
    };
    norm_to_output(norm)
}

fn model_from_path(path: &str) -> Option<String> {
    // Gemini: /v1beta/models/gemini-2.5-flash:generateContent
    if let Some(pos) = path.find("/models/") {
        let rest = &path[pos + 8..];
        if let Some(colon) = rest.find(':') {
            if colon > 0 {
                return Some(rest[..colon].to_string());
            }
        }
    }
    None
}

/// Build a unified event (llm or http) from a recorded HTTP exchange.
pub fn event_from_exchange(
    ts_ms: f64,
    wall_ms: f64,
    req: &HttpRequest,
    resp: &HttpResponse,
    ts_fallback: f64,
) -> Event {
    let ts = if ts_ms == 0.0 { ts_fallback } else { ts_ms };
    if let Some(provider) = classify(&req.method, &req.path) {
        let req_json = req.body.clone().unwrap_or(Value::Null);
        let model = req_json
            .get("model")
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
            .or_else(|| model_from_path(&req.path))
            .unwrap_or_else(|| "llm".to_string());

        let raw = decode_body(&resp.body, &resp.body_encoding);
        let text = String::from_utf8_lossy(&raw).to_string();
        let content_type = header_get(&resp.headers, "content-type")
            .cloned()
            .unwrap_or_default();
        let (output, usage) = normalize_response(provider, resp.status, &content_type, &text);

        let mut ev = Event::new("llm", "model");
        ev.name = Some(model);
        ev.ts_ms = ts;
        ev.wall_ms = wall_ms;
        ev.input = Some(req_json);
        ev.output = Some(output);
        ev.usage = usage;
        ev.request = Some(req.clone());
        ev.response = Some(resp.clone());
        ev
    } else {
        let mut ev = Event::new("http", "exchange");
        ev.name = Some(format!("{} {}", req.method, normalize_path(&req.path)));
        ev.ts_ms = ts;
        ev.wall_ms = wall_ms;
        ev.request = Some(req.clone());
        ev.response = Some(resp.clone());
        ev
    }
}

/// mocktape-style path normalization: strip a trailing slash (except root).
pub fn normalize_path(path: &str) -> String {
    if path.len() > 1 && path.ends_with('/') {
        path[..path.len() - 1].to_string()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_known_llm_endpoints() {
        assert_eq!(classify("POST", "/v1/messages"), Some(Provider::Anthropic));
        assert_eq!(
            classify("post", "/v1/chat/completions"),
            Some(Provider::OpenAiChat)
        );
        assert_eq!(
            classify("POST", "/openai/deployments/x/chat/completions"),
            Some(Provider::OpenAiChat)
        );
        assert_eq!(
            classify("POST", "/v1/responses"),
            Some(Provider::OpenAiResponses)
        );
        assert_eq!(
            classify("POST", "/v1beta/models/gemini-2.5-flash:generateContent"),
            Some(Provider::Gemini)
        );
        assert_eq!(classify("POST", "/api/chat"), Some(Provider::Ollama));
        assert_eq!(classify("GET", "/v1/messages"), None);
        assert_eq!(classify("POST", "/v1/messages/count_tokens"), None);
        assert_eq!(classify("POST", "/v1/embeddings"), None);
        assert_eq!(classify("POST", "/users"), None);
    }

    #[test]
    fn body_encoding_roundtrips() {
        let raw = br#"{"b": 2, "a": 1}"#;
        let (body, enc) = encode_body(raw, "application/json");
        assert_eq!(enc, "json");
        let decoded = decode_body(&body, &enc);
        let v: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(v["a"], 1);

        let (body, enc) = encode_body(b"hello world", "text/plain");
        assert_eq!(enc, "text");
        assert_eq!(decode_body(&body, &enc), b"hello world");

        let bin: Vec<u8> = vec![0, 159, 146, 150, 0, 255];
        let (body, enc) = encode_body(&bin, "application/octet-stream");
        assert_eq!(enc, "base64");
        assert_eq!(decode_body(&body, &enc), bin);

        assert_eq!(
            encode_body(b"", "application/json"),
            (None, "none".to_string())
        );
    }

    #[test]
    fn normalizes_openai_chat_json() {
        let body = r#"{
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "message": {
                "role": "assistant",
                "content": "Let me check.",
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "search", "arguments": "{\"q\": \"price\"}"}}]
            }, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 7}
        }"#;
        let (out, usage) = normalize_response(Provider::OpenAiChat, 200, "application/json", body);
        assert_eq!(out["text"], "Let me check.");
        assert_eq!(out["tool_calls"][0]["name"], "search");
        assert_eq!(out["tool_calls"][0]["arguments"]["q"], "price");
        assert_eq!(out["stop_reason"], "tool_calls");
        assert_eq!(
            usage.unwrap(),
            json!({"input_tokens": 12, "output_tokens": 7})
        );
    }

    #[test]
    fn normalizes_anthropic_json() {
        let body = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5",
            "content":[{"type":"text","text":"Hi"},{"type":"tool_use","id":"toolu_1","name":"add","input":{"a":2,"b":3}}],
            "stop_reason":"tool_use","usage":{"input_tokens":42,"output_tokens":17}}"#;
        let (out, usage) = normalize_response(Provider::Anthropic, 200, "application/json", body);
        assert_eq!(out["text"], "Hi");
        assert_eq!(out["tool_calls"][0]["arguments"], json!({"a": 2, "b": 3}));
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(
            usage.unwrap(),
            json!({"input_tokens": 42, "output_tokens": 17})
        );
    }

    #[test]
    fn normalizes_anthropic_sse() {
        let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"The answer \"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"is 5.\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"add\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":2,\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"b\\\":3}\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":17}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (out, usage) = normalize_response(Provider::Anthropic, 200, "text/event-stream", body);
        assert_eq!(out["text"], "The answer is 5.");
        assert_eq!(out["tool_calls"][0]["name"], "add");
        assert_eq!(out["tool_calls"][0]["arguments"], json!({"a": 2, "b": 3}));
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(
            usage.unwrap(),
            json!({"input_tokens": 42, "output_tokens": 17})
        );
    }

    #[test]
    fn normalizes_openai_chat_sse() {
        let body =
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n\
data: [DONE]\n\n";
        let (out, usage) = normalize_response(Provider::OpenAiChat, 200, "text/event-stream", body);
        assert_eq!(out["text"], "Hello");
        assert_eq!(out["stop_reason"], "stop");
        assert_eq!(
            usage.unwrap(),
            json!({"input_tokens": 5, "output_tokens": 2})
        );
    }

    #[test]
    fn error_responses_keep_status() {
        let (out, usage) = normalize_response(
            Provider::Anthropic,
            429,
            "application/json",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
        );
        assert_eq!(out["status"], 429);
        assert_eq!(out["error"]["type"], "rate_limit_error");
        assert!(usage.is_none());
    }

    fn http_req(method: &str, path: &str, body: Value) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            path: path.into(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: Some(body),
            body_encoding: "json".into(),
        }
    }

    #[test]
    fn exchange_with_llm_path_becomes_llm_event() {
        let req = http_req(
            "POST",
            "/v1/messages",
            json!({"model": "claude-sonnet-4-5", "messages": []}),
        );
        let resp = HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: Some(Value::String(
                "{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"stop_reason\":\"end_turn\"}"
                    .into(),
            )),
            body_encoding: "text".into(),
        };
        let ev = event_from_exchange(10.0, 5.0, &req, &resp, 0.0);
        assert_eq!(ev.layer, "llm");
        assert_eq!(ev.kind, "model");
        assert_eq!(ev.name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(ev.output.as_ref().unwrap()["text"], "hi");
        assert!(ev.request.is_some() && ev.response.is_some());

        let req2 = http_req("GET", "/users", json!({}));
        let ev2 = event_from_exchange(
            10.0,
            5.0,
            &req2,
            &HttpResponse {
                status: 200,
                ..Default::default()
            },
            0.0,
        );
        assert_eq!(ev2.layer, "http");
        assert_eq!(ev2.kind, "exchange");
        assert_eq!(ev2.name.as_deref(), Some("GET /users"));
    }
}
