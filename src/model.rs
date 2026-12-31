//! Unified trace model.
//!
//! One tape = one directory with `trace.jsonl` + `meta.json` (the flight-recorder
//! contract from tapedeck / mcptape, extended with a `layer` field and a shared
//! millisecond clock so LLM, MCP and HTTP events line up on one timeline):
//!
//! ```text
//! .tape/runs/<timestamp>-<name>/
//!     meta.json     run header (layers, counts, upstream, server command, ...)
//!     trace.jsonl   one Event per line, schema-versioned (v = 2)
//! ```
//!
//! Layers and their event shapes:
//!
//! * `llm` — a model call captured at the HTTP layer (`kind: "model"`):
//!   `name` = model, `input` = request JSON, `output` = normalized answer
//!   (`{text, tool_calls, stop_reason}`), `usage`, plus the full HTTP
//!   `request`/`response` for byte-faithful replay.
//! * `mcp` — a JSON-RPC message on an MCP stdio session (mcptape shape:
//!   `dir`, `kind` request|response|notification, `method`, `id`, `params`,
//!   `payload`, `for_method`, `for_params`).
//! * `http` — a generic HTTP exchange (`kind: "exchange"`, `request`/`response`).
//! * `tool` / `mark` — legacy tapedeck `tape.call` events (`input`/`output`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Unified trace schema version (legacy tapedeck / mcptape traces use v = 1).
pub const UNIFIED_VERSION: u32 = 2;

fn default_v() -> u32 {
    UNIFIED_VERSION
}

fn default_encoding() -> String {
    "none".to_string()
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

/// Round to 3 decimals for stable, readable JSON numbers.
pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// A recorded HTTP request (headers already stripped of volatile / secret ones).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    /// Path only, no query string (e.g. `/v1/messages`).
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Body: parsed JSON when `body_encoding == "json"`, a string when
    /// `"text"`, base64 when `"base64"`, absent when `"none"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default = "default_encoding")]
    pub body_encoding: String,
}

/// A recorded HTTP response.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default = "default_encoding")]
    pub body_encoding: String,
}

/// One step on the tape. Fields are shared across layers and serialized only
/// when present, so each line stays self-contained and diff-friendly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    #[serde(default = "default_v")]
    pub v: u32,
    /// Step index in chronological (record) order.
    #[serde(default)]
    pub i: usize,
    /// `llm` | `mcp` | `http` | `tool` | `mark`
    #[serde(default)]
    pub layer: String,
    /// Layer-specific kind: llm `model`; mcp `request|response|notification`;
    /// http `exchange`; legacy tapedeck `model|tool|mark`.
    #[serde(default)]
    pub kind: String,
    /// Human label: model name (llm), method (mcp), "GET /path" (http), call name (tapedeck).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Milliseconds since the recording started — the cross-layer clock.
    #[serde(default)]
    pub ts_ms: f64,
    /// Duration of the operation (responses / exchanges / model calls).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wall_ms: f64,
    /// Absolute unix-epoch ms; only used in observed traces exchanged between
    /// `tape ci` and child `tape play` processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_unix_ms: Option<f64>,

    // ---- llm / tool / mark ----
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,

    // ---- mcp (mcptape event shape) ----
    /// `c2s` | `s2c`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// Responses: `{"result": ...}` or `{"error": ...}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    /// Responses: echo of the request method/params they answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_params: Option<Value>,

    // ---- http / llm exchange ----
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<HttpRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<HttpResponse>,

    /// Free-form annotations (e.g. observed-trace drift markers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl Default for Event {
    fn default() -> Self {
        Event {
            v: UNIFIED_VERSION,
            i: 0,
            layer: String::new(),
            kind: String::new(),
            name: None,
            ts_ms: 0.0,
            wall_ms: 0.0,
            ts_unix_ms: None,
            input: None,
            output: None,
            error: None,
            usage: None,
            dir: None,
            id: None,
            method: None,
            params: None,
            payload: None,
            for_method: None,
            for_params: None,
            request: None,
            response: None,
            meta: None,
        }
    }
}

impl Event {
    pub fn new(layer: &str, kind: &str) -> Self {
        Event {
            layer: layer.to_string(),
            kind: kind.to_string(),
            ..Default::default()
        }
    }

    /// Layer of the event, normalizing legacy tapedeck kinds.
    pub fn layer_str(&self) -> &str {
        if self.layer.is_empty() {
            "llm"
        } else {
            &self.layer
        }
    }

    /// Display name: explicit name, mcp method, or http "METHOD path".
    pub fn label(&self) -> String {
        if let Some(n) = &self.name {
            if !n.is_empty() {
                return n.clone();
            }
        }
        if let Some(m) = &self.method {
            return m.clone();
        }
        if let Some(r) = &self.request {
            return format!("{} {}", r.method, r.path);
        }
        String::new()
    }

    /// One-line human summary used by `tape report` and diff context.
    pub fn summary(&self) -> String {
        match self.layer_str() {
            "mcp" => {
                let dir = self.dir.clone().unwrap_or_default();
                match self.kind.as_str() {
                    "request" => {
                        let m = self.method.clone().unwrap_or_default();
                        let mut s = format!("{dir} request {m}");
                        if m == "tools/call" {
                            if let Some(n) = self.params.as_ref().and_then(|p| p.get("name")) {
                                s.push_str(&format!(" {}", compact_inline(n, 60)));
                            }
                        }
                        if m == "initialize" {
                            s = format!("{dir} request initialize");
                        }
                        s
                    }
                    "response" => {
                        let m = self.for_method.clone().unwrap_or_default();
                        format!("{dir} response {m}")
                    }
                    "notification" => {
                        format!(
                            "{dir} notification {}",
                            self.method.clone().unwrap_or_default()
                        )
                    }
                    other => format!("{dir} {other}"),
                }
            }
            "llm" => {
                let name = self.label();
                let mut s = format!("{} {}", self.kind, name);
                if let Some(u) = &self.usage {
                    let it = u.get("input_tokens").and_then(|v| v.as_u64());
                    let ot = u.get("output_tokens").and_then(|v| v.as_u64());
                    if it.is_some() || ot.is_some() {
                        s.push_str(&format!(
                            " [in {} / out {} tok]",
                            it.unwrap_or(0),
                            ot.unwrap_or(0)
                        ));
                    }
                }
                if let Some(t) = self.output.as_ref().and_then(answer_text) {
                    s.push_str(&format!(" -> {}", compact_inline(&Value::String(t), 70)));
                } else if let Some(e) = &self.error {
                    s.push_str(&format!(" !! {e}"));
                }
                s
            }
            "http" => {
                let mut s = format!("{} {}", self.kind, self.label());
                if let Some(r) = &self.response {
                    s.push_str(&format!(" -> {}", r.status));
                }
                s
            }
            other => format!("{} {} {}", other, self.kind, self.label()),
        }
    }
}

/// Text of an LLM output value: `output.text` when it is the normalized
/// `{text, tool_calls, stop_reason}` shape, raw string for legacy events.
pub fn answer_text(output: &Value) -> Option<String> {
    match output {
        Value::String(s) => Some(s.clone()),
        Value::Object(m) => {
            if let Some(Value::String(t)) = m.get("text") {
                return Some(t.clone());
            }
            None
        }
        _ => None,
    }
}

/// Compact single-line JSON (or raw string) truncated to `limit` chars.
pub fn compact_inline(v: &Value, limit: usize) -> String {
    let text = match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    truncate(&text, limit)
}

pub fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let cut: String = text.chars().take(limit.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// Which on-disk format a run was loaded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFormat {
    Unified,
    Tapedeck,
    Mcptape,
    Mocktape,
}

impl SourceFormat {
    pub fn label(&self) -> &'static str {
        match self {
            SourceFormat::Unified => "tape",
            SourceFormat::Tapedeck => "tapedeck",
            SourceFormat::Mcptape => "mcptape",
            SourceFormat::Mocktape => "mocktape",
        }
    }
}

/// A loaded run: events normalized to the unified model + the original meta.
#[derive(Clone, Debug)]
pub struct Run {
    /// Directory (or cassette file) the run was loaded from.
    pub dir: Option<std::path::PathBuf>,
    pub name: String,
    pub meta: Value,
    pub events: Vec<Event>,
    pub source: SourceFormat,
}

impl Run {
    pub fn layer_count(&self, layer: &str) -> usize {
        self.events
            .iter()
            .filter(|e| e.layer_str() == layer)
            .count()
    }

    pub fn has_layer(&self, layer: &str) -> bool {
        self.layer_count(layer) > 0
    }

    /// Layers present, in canonical order.
    pub fn layers(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for l in ["llm", "mcp", "http", "tool", "mark"] {
            if self.has_layer(l) {
                out.push(l);
            }
        }
        out
    }

    pub fn steps(&self) -> usize {
        self.events.len()
    }

    /// `llm=4, mcp=8` style breakdown.
    pub fn breakdown(&self) -> String {
        let layers = self.layers();
        if layers.is_empty() {
            return "empty".to_string();
        }
        layers
            .iter()
            .map(|l| format!("{}={}", l, self.layer_count(l)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answer_text_reads_normalized_and_legacy_outputs() {
        assert_eq!(
            answer_text(&json!({"text": "hello", "stop_reason": "end_turn"})).unwrap(),
            "hello"
        );
        assert_eq!(
            answer_text(&Value::String("legacy".into())).unwrap(),
            "legacy"
        );
        assert!(answer_text(&json!({"content": []})).is_none());
    }

    #[test]
    fn compact_inline_truncates() {
        let long = "x".repeat(50);
        let out = compact_inline(&Value::String(long), 10);
        assert_eq!(out.chars().count(), 10);
        assert!(out.ends_with('…'));
        assert_eq!(compact_inline(&json!({"a": 1}), 40), "{\"a\":1}");
    }

    #[test]
    fn mcp_request_summary_names_the_tool() {
        let mut e = Event::new("mcp", "request");
        e.dir = Some("c2s".into());
        e.method = Some("tools/call".into());
        e.params = Some(json!({"name": "search", "arguments": {"q": "x"}}));
        assert_eq!(e.summary(), "c2s request tools/call search");
    }

    #[test]
    fn layer_breakdown_counts() {
        let run = Run {
            dir: None,
            name: "x".into(),
            meta: json!({}),
            events: vec![
                Event::new("llm", "model"),
                Event::new("mcp", "request"),
                Event::new("mcp", "response"),
            ],
            source: SourceFormat::Unified,
        };
        assert_eq!(run.breakdown(), "llm=1, mcp=2");
        assert_eq!(run.steps(), 3);
    }
}
