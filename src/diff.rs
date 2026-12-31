//! Cross-layer diff: compare two runs and explain, in one sentence, what
//! drifted and where.
//!
//! Alignment is per layer, because each layer drifts differently:
//!
//! * **LLM** (and legacy tapedeck `tool` / `mark` events) — positional, the
//!   k-th model call of run B against the k-th model call of run A. Changing
//!   the k-th request or its answer is content drift; a different call site
//!   or a different number of calls is structural drift.
//! * **MCP** — content-based (mcptape's rule): a `tools/call` is matched to
//!   the earliest unconsumed recorded call with the same method and JSON-equal
//!   params. Different params → `tool call 参数变了`; different result →
//!   `tool 结果变了`; recorded call never made → structural.
//! * **HTTP** — matched by method + normalized path + canonical query + body
//!   fingerprint; the response status/body is compared for matched calls.
//!
//! Exit codes (CI contract, same as the legacy tools):
//! `0` identical · `1` content drift · `2` structural drift.

use crate::http::request_key;
use crate::llm::normalize_path;
use crate::model::*;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

pub const EXIT_SAME: i32 = 0;
pub const EXIT_OUTPUT_DRIFT: i32 = 1;
pub const EXIT_STRUCTURE_DRIFT: i32 = 2;

#[derive(Clone, Debug)]
pub struct Drift {
    /// Step number used in annotations and the summary (baseline step when possible).
    pub step: usize,
    pub layer: String,
    /// Machine-readable code (tool_call_args, final_answer, ...).
    pub code: String,
    pub structural: bool,
    /// Short Chinese title: `tool call 参数变了`, `最终答案漂移`, ...
    pub title: String,
    pub detail: String,
    pub a: Option<String>,
    pub b: Option<String>,
    pub context: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DiffReport {
    pub a_name: String,
    pub b_name: String,
    pub a_steps: usize,
    pub b_steps: usize,
    pub a_breakdown: String,
    pub b_breakdown: String,
    pub drifts: Vec<Drift>,
}

// ---------------------------------------------------------------------------
// JSON equality (number-tolerant) + formatting
// ---------------------------------------------------------------------------

pub fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                true
            } else if let (Some(fx), Some(fy)) = (x.as_f64(), y.as_f64()) {
                (fx - fy).abs() < 1e-9
            } else {
                false
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| json_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).map(|w| json_eq(v, w)).unwrap_or(false))
        }
        _ => a == b,
    }
}

pub fn json_eq_opt(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (None, Some(Value::Null)) | (Some(Value::Null), None) => true,
        (Some(x), Some(y)) => json_eq(x, y),
        _ => false,
    }
}

fn fmt_val(v: Option<&Value>, limit: usize) -> String {
    match v {
        None | Some(Value::Null) => "-".to_string(),
        Some(v) => compact_inline(v, limit),
    }
}

fn changed_fields(a: Option<&Value>, b: Option<&Value>) -> Vec<String> {
    match (a, b) {
        (Some(Value::Object(ma)), Some(Value::Object(mb))) => {
            let mut keys: BTreeSet<&String> = BTreeSet::new();
            keys.extend(ma.keys());
            keys.extend(mb.keys());
            keys.into_iter()
                .filter(|k| !json_eq_opt(&ma.get(*k).cloned(), &mb.get(*k).cloned()))
                .cloned()
                .collect()
        }
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn diff_runs(a: &Run, b: &Run, context: usize) -> DiffReport {
    let mut report = DiffReport {
        a_name: a.name.clone(),
        b_name: b.name.clone(),
        a_steps: a.steps(),
        b_steps: b.steps(),
        a_breakdown: a.breakdown(),
        b_breakdown: b.breakdown(),
        drifts: Vec::new(),
    };
    for layer in ["llm", "tool", "mark"] {
        diff_positional(a, b, layer, context, &mut report.drifts);
    }
    diff_mcp(a, b, context, &mut report.drifts);
    diff_http(a, b, context, &mut report.drifts);
    report.drifts.sort_by_key(|d| (d.step, d.layer.clone()));
    report
}

fn events_of<'a>(run: &'a Run, layer: &str) -> Vec<&'a Event> {
    run.events
        .iter()
        .filter(|e| e.layer_str() == layer)
        .collect()
}

fn context_lines(a: &Run, step: usize, context: usize) -> Vec<String> {
    if context == 0 {
        return Vec::new();
    }
    let before: Vec<&Event> = a.events.iter().filter(|e| e.i < step).collect();
    let start = before.len().saturating_sub(context);
    before[start..]
        .iter()
        .map(|e| format!("step {}  [{}] {}", e.i, e.layer_str(), e.summary()))
        .collect()
}

// ---------------------------------------------------------------------------
// Positional layers: llm / tool / mark (legacy tapedeck also lives here)
// ---------------------------------------------------------------------------

fn diff_positional(a: &Run, b: &Run, layer: &str, context: usize, drifts: &mut Vec<Drift>) {
    let ae = events_of(a, layer);
    let be = events_of(b, layer);
    if ae.is_empty() && be.is_empty() {
        return;
    }
    let final_a = if layer == "llm" {
        ae.last().map(|e| e.i)
    } else {
        None
    };
    let final_b = if layer == "llm" {
        be.last().map(|e| e.i)
    } else {
        None
    };

    let n = ae.len().max(be.len());
    for k in 0..n {
        let (ea, eb) = (ae.get(k).copied(), be.get(k).copied());
        match (ea, eb) {
            (Some(ea), None) => {
                let (title, detail) = match layer {
                    "llm" => (
                        "缺少 LLM 调用",
                        format!(
                            "录制中有 step {} 的模型调用 ({})，本次运行没有发生",
                            ea.i,
                            ea.label()
                        ),
                    ),
                    "tool" => (
                        "缺少 tool 调用",
                        format!(
                            "录制中有 step {} 的 tool 调用 ({})，本次运行没有发生",
                            ea.i,
                            ea.label()
                        ),
                    ),
                    _ => (
                        "缺少 mark",
                        format!(
                            "录制中有 step {} 的 mark ({})，本次运行没有发生",
                            ea.i,
                            ea.label()
                        ),
                    ),
                };
                drifts.push(Drift {
                    step: ea.i,
                    layer: layer.to_string(),
                    code: "step_removed".into(),
                    structural: true,
                    title: title.into(),
                    detail,
                    a: Some(ea.summary()),
                    b: None,
                    context: context_lines(a, ea.i, context),
                });
                return;
            }
            (None, Some(eb)) => {
                let title = match layer {
                    "llm" => "多出 LLM 调用",
                    "tool" => "多出 tool 调用",
                    _ => "多出 mark",
                };
                drifts.push(Drift {
                    step: eb.i,
                    layer: layer.to_string(),
                    code: "step_added".into(),
                    structural: true,
                    title: title.into(),
                    detail: format!("本次运行在 step {} 多出 {} ({})", eb.i, eb.kind, eb.label()),
                    a: None,
                    b: Some(eb.summary()),
                    context: Vec::new(),
                });
                return;
            }
            (Some(ea), Some(eb)) => {
                if ea.kind != eb.kind || ea.name != eb.name {
                    let title = match layer {
                        "llm" => "LLM 调用变了",
                        "tool" => "tool 调用变了",
                        _ => "mark 变了",
                    };
                    drifts.push(Drift {
                        step: ea.i,
                        layer: layer.to_string(),
                        code: "call_site_changed".into(),
                        structural: true,
                        title: title.into(),
                        detail: format!(
                            "A: {}:{}  →  B: {}:{}",
                            ea.kind,
                            ea.label(),
                            eb.kind,
                            eb.label()
                        ),
                        a: Some(format!("{}:{}", ea.kind, ea.label())),
                        b: Some(format!("{}:{}", eb.kind, eb.label())),
                        context: context_lines(a, ea.i, context),
                    });
                    return;
                }
                if layer == "mark" {
                    continue;
                }
                if ea.error != eb.error {
                    drifts.push(Drift {
                        step: ea.i,
                        layer: layer.to_string(),
                        code: "error_changed".into(),
                        structural: false,
                        title: "调用报错变化".into(),
                        detail: format!("{}: {}", ea.label(), ea.kind),
                        a: Some(ea.error.clone().unwrap_or_else(|| "-".into())),
                        b: Some(eb.error.clone().unwrap_or_else(|| "-".into())),
                        context: context_lines(a, ea.i, context),
                    });
                    return;
                }
                let input_changed = !json_eq_opt(&ea.input, &eb.input);
                let output_changed = !json_eq_opt(&ea.output, &eb.output);
                if !input_changed && !output_changed {
                    continue;
                }
                let is_final = final_a == Some(ea.i) && final_b == Some(eb.i);
                let (code, title) = if is_final {
                    ("final_answer", "最终答案漂移")
                } else if layer == "llm" {
                    if input_changed && output_changed {
                        ("llm_input_output", "LLM 请求和输出都变了")
                    } else if input_changed {
                        ("llm_input", "LLM 请求变了")
                    } else {
                        ("llm_output", "LLM 输出漂移")
                    }
                } else {
                    if input_changed && output_changed {
                        ("tool_input_output", "tool 调用参数和输出都变了")
                    } else if input_changed {
                        ("tool_input", "tool 调用参数变了")
                    } else {
                        ("tool_output", "tool 输出变了")
                    }
                };

                let mut parts: Vec<String> = Vec::new();
                if input_changed {
                    let ch = changed_fields(ea.input.as_ref(), eb.input.as_ref());
                    if ch.is_empty() {
                        parts.push("入参变了".to_string());
                    } else {
                        parts.push(format!("入参变化字段: {}", ch.join(", ")));
                    }
                }
                if output_changed {
                    parts.push("输出变了".to_string());
                }
                if let Some(u) = &eb.usage {
                    if let Some(ua) = &ea.usage {
                        if !json_eq(ua, u) {
                            parts.push(format!(
                                "usage: {} → {}",
                                compact_inline(ua, 80),
                                compact_inline(u, 80)
                            ));
                        }
                    }
                }
                let detail = if is_final {
                    match (
                        answer_text_of(ea.output.as_ref()),
                        answer_text_of(eb.output.as_ref()),
                    ) {
                        (Some(ta), Some(tb)) if ta != tb => {
                            format!(
                                "最终回答变了: \"{}\" → \"{}\"",
                                truncate(&ta, 120),
                                truncate(&tb, 120)
                            )
                        }
                        _ => format!(
                            "最后一步 ({} {}) {}：{}",
                            ea.kind,
                            ea.label(),
                            if input_changed && output_changed {
                                "请求与输出都变了"
                            } else if input_changed {
                                "请求变了，最终答案随之漂移"
                            } else {
                                "输出变了"
                            },
                            parts.join("; ")
                        ),
                    }
                } else {
                    format!("{} ({}): {}", ea.kind, ea.label(), parts.join("; "))
                };

                let (av, bv) = if input_changed && !output_changed {
                    (
                        fmt_val(ea.input.as_ref(), 300),
                        fmt_val(eb.input.as_ref(), 300),
                    )
                } else {
                    (
                        fmt_val(ea.output.as_ref(), 300),
                        fmt_val(eb.output.as_ref(), 300),
                    )
                };

                drifts.push(Drift {
                    step: ea.i,
                    layer: layer.to_string(),
                    code: code.into(),
                    structural: false,
                    title: title.into(),
                    detail,
                    a: Some(av),
                    b: Some(bv),
                    context: context_lines(a, ea.i, context),
                });
                return;
            }
            (None, None) => unreachable!(),
        }
    }
}

fn answer_text_of(v: Option<&Value>) -> Option<String> {
    v.and_then(answer_text)
}

// ---------------------------------------------------------------------------
// MCP: content-based matching (mcptape rule)
// ---------------------------------------------------------------------------

fn tool_name(e: &Event) -> String {
    e.params
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("?")
        .to_string()
}

fn tool_args(e: &Event) -> Option<&Value> {
    e.params.as_ref().and_then(|p| p.get("arguments"))
}

fn mcp_response_of<'a>(run: &'a Run, req: &Event) -> Option<&'a Event> {
    let pos = run.events.iter().position(|e| std::ptr::eq(e, req))?;
    run.events[pos + 1..].iter().find(|e| {
        e.layer_str() == "mcp"
            && e.dir.as_deref() == Some("s2c")
            && e.kind == "response"
            && e.id == req.id
    })
}

fn diff_mcp(a: &Run, b: &Run, context: usize, drifts: &mut Vec<Drift>) {
    let a_mcp: Vec<&Event> = events_of(a, "mcp");
    let b_mcp: Vec<&Event> = events_of(b, "mcp");
    if a_mcp.is_empty() && b_mcp.is_empty() {
        return;
    }
    let is_req = |e: &&Event| e.dir.as_deref() == Some("c2s") && e.kind == "request";
    let a_reqs: Vec<&Event> = a_mcp.iter().filter(|e| is_req(e)).copied().collect();
    let b_reqs: Vec<&Event> = b_mcp.iter().filter(|e| is_req(e)).copied().collect();
    let mut consumed: HashSet<usize> = HashSet::new();

    for breq in &b_reqs {
        let method = breq.method.clone().unwrap_or_default();
        let params = breq.params.clone().unwrap_or(Value::Null);

        // 1. exact content match: earliest unconsumed with same method + params
        let exact = a_reqs.iter().enumerate().find(|(ai, ar)| {
            !consumed.contains(ai)
                && ar.method == breq.method
                && (method == "initialize"
                    || json_eq(ar.params.as_ref().unwrap_or(&Value::Null), &params))
        });
        if let Some((ai, areq)) = exact {
            consumed.insert(ai);
            if let (Some(aresp), Some(bresp)) = (mcp_response_of(a, areq), mcp_response_of(b, breq))
            {
                let ap = aresp.payload.as_ref().unwrap_or(&Value::Null);
                let bp = bresp.payload.as_ref().unwrap_or(&Value::Null);
                if !json_eq(ap, bp) {
                    let title = if method == "tools/call" {
                        "tool 结果变了"
                    } else {
                        "MCP 响应变了"
                    };
                    let detail = if method == "tools/call" {
                        format!("{}: 返回结果变了", tool_name(areq))
                    } else {
                        format!("{method} 响应变了")
                    };
                    drifts.push(Drift {
                        step: areq.i,
                        layer: "mcp".into(),
                        code: "mcp_result".into(),
                        structural: false,
                        title: title.into(),
                        detail,
                        a: Some(fmt_val(Some(ap), 300)),
                        b: Some(fmt_val(Some(bp), 300)),
                        context: context_lines(a, areq.i, context),
                    });
                    return;
                }
            }
            continue;
        }

        // 2. no exact match: earliest unconsumed same-method counterpart explains the drift
        let counterpart = a_reqs
            .iter()
            .enumerate()
            .find(|(ai, ar)| !consumed.contains(ai) && ar.method == breq.method);
        if let Some((ai, areq)) = counterpart {
            consumed.insert(ai);
            if method == "tools/call" {
                let aname = tool_name(areq);
                let bname = tool_name(breq);
                let aargs = tool_args(areq).cloned().unwrap_or(Value::Null);
                let bargs = tool_args(breq).cloned().unwrap_or(Value::Null);
                if aname != bname {
                    drifts.push(Drift {
                        step: areq.i,
                        layer: "mcp".into(),
                        code: "tool_call_changed".into(),
                        structural: false,
                        title: "tool call 变了".into(),
                        detail: format!("调用的 tool 从 {aname} 变为 {bname}"),
                        a: Some(format!("{aname} {}", fmt_val(Some(&aargs), 200))),
                        b: Some(format!("{bname} {}", fmt_val(Some(&bargs), 200))),
                        context: context_lines(a, areq.i, context),
                    });
                } else if !json_eq(&aargs, &bargs) {
                    let ch = changed_fields(Some(&aargs), Some(&bargs));
                    let detail = if ch.is_empty() {
                        format!(
                            "{aname}: 参数从 {} 变为 {}",
                            fmt_val(Some(&aargs), 160),
                            fmt_val(Some(&bargs), 160)
                        )
                    } else {
                        format!("{aname}: 参数变化字段: {}", ch.join(", "))
                    };
                    drifts.push(Drift {
                        step: areq.i,
                        layer: "mcp".into(),
                        code: "tool_call_args".into(),
                        structural: false,
                        title: "tool call 参数变了".into(),
                        detail,
                        a: Some(fmt_val(Some(&aargs), 300)),
                        b: Some(fmt_val(Some(&bargs), 300)),
                        context: context_lines(a, areq.i, context),
                    });
                } else {
                    // same tool + same args but response missing in one run: fall through as structural
                    drifts.push(Drift {
                        step: areq.i,
                        layer: "mcp".into(),
                        code: "mcp_result".into(),
                        structural: false,
                        title: "tool 结果变了".into(),
                        detail: format!("{aname}: 录制有响应，本次运行没有响应"),
                        a: Some("recorded response".into()),
                        b: Some("-".into()),
                        context: context_lines(a, areq.i, context),
                    });
                }
            } else {
                let apar = areq.params.clone().unwrap_or(Value::Null);
                let ch = changed_fields(Some(&apar), Some(&params));
                let detail = if ch.is_empty() {
                    format!(
                        "{method}: 参数从 {} 变为 {}",
                        fmt_val(Some(&apar), 160),
                        fmt_val(Some(&params), 160)
                    )
                } else {
                    format!("{method}: 参数变化字段: {}", ch.join(", "))
                };
                drifts.push(Drift {
                    step: areq.i,
                    layer: "mcp".into(),
                    code: "mcp_args".into(),
                    structural: false,
                    title: "MCP 调用参数变了".into(),
                    detail,
                    a: Some(fmt_val(Some(&apar), 300)),
                    b: Some(fmt_val(Some(&params), 300)),
                    context: context_lines(a, areq.i, context),
                });
            }
            return;
        }

        // 3. call exists only in B
        let detail = if method == "tools/call" {
            format!(
                "多出 tools/call {} {}",
                tool_name(breq),
                fmt_val(tool_args(breq), 160)
            )
        } else {
            format!("多出 {method} {}", fmt_val(Some(&params), 160))
        };
        drifts.push(Drift {
            step: breq.i,
            layer: "mcp".into(),
            code: "mcp_added".into(),
            structural: true,
            title: "多出 MCP 调用".into(),
            detail,
            a: None,
            b: Some(breq.summary()),
            context: Vec::new(),
        });
        return;
    }

    // recorded calls that never happened
    if let Some((_, areq)) = a_reqs
        .iter()
        .enumerate()
        .find(|(ai, _)| !consumed.contains(ai))
    {
        let method = areq.method.clone().unwrap_or_default();
        let detail = if method == "tools/call" {
            format!(
                "录制中的 tools/call {} {} 未发生",
                tool_name(areq),
                fmt_val(tool_args(areq), 160)
            )
        } else {
            format!("录制中的 {method} 调用未发生")
        };
        drifts.push(Drift {
            step: areq.i,
            layer: "mcp".into(),
            code: "mcp_missing".into(),
            structural: true,
            title: "录制中的 MCP 调用未发生".into(),
            detail,
            a: Some(areq.summary()),
            b: None,
            context: context_lines(a, areq.i, context),
        });
    }
}

// ---------------------------------------------------------------------------
// HTTP: interaction-key matching
// ---------------------------------------------------------------------------

fn diff_http(a: &Run, b: &Run, context: usize, drifts: &mut Vec<Drift>) {
    let a_http: Vec<&Event> = events_of(a, "http");
    let b_http: Vec<&Event> = events_of(b, "http");
    if a_http.is_empty() && b_http.is_empty() {
        return;
    }
    let key_of = |e: &Event| -> Option<String> { e.request.as_ref().map(request_key) };
    let mut consumed: HashSet<usize> = HashSet::new();

    for bev in &b_http {
        let Some(breq) = bev.request.as_ref() else {
            continue;
        };
        let bkey = request_key(breq);

        let exact = a_http.iter().enumerate().find(|(ai, aev)| {
            !consumed.contains(ai) && key_of(aev).as_deref() == Some(bkey.as_str())
        });
        if let Some((ai, aev)) = exact {
            consumed.insert(ai);
            if let (Some(aresp), Some(bresp)) = (aev.response.as_ref(), bev.response.as_ref()) {
                if aresp.status != bresp.status || !json_eq_opt(&aresp.body, &bresp.body) {
                    drifts.push(Drift {
                        step: aev.i,
                        layer: "http".into(),
                        code: "http_response".into(),
                        structural: false,
                        title: "HTTP 响应变了".into(),
                        detail: format!(
                            "{}: 状态 {} → {}",
                            aev.label(),
                            aresp.status,
                            bresp.status
                        ),
                        a: Some(format!(
                            "{} {}",
                            aresp.status,
                            fmt_val(aresp.body.as_ref(), 240)
                        )),
                        b: Some(format!(
                            "{} {}",
                            bresp.status,
                            fmt_val(bresp.body.as_ref(), 240)
                        )),
                        context: context_lines(a, aev.i, context),
                    });
                    return;
                }
            }
            continue;
        }

        // same method + path, different query or body
        let counterpart = a_http.iter().enumerate().find(|(ai, aev)| {
            !consumed.contains(ai)
                && aev
                    .request
                    .as_ref()
                    .map(|r| {
                        r.method.eq_ignore_ascii_case(&breq.method)
                            && normalize_path(&r.path) == normalize_path(&breq.path)
                    })
                    .unwrap_or(false)
        });
        if let Some((ai, aev)) = counterpart {
            consumed.insert(ai);
            let areq = aev.request.as_ref().unwrap();
            let mut parts = Vec::new();
            if areq.query != breq.query {
                parts.push(format!(
                    "query: {} → {}",
                    if areq.query.is_empty() {
                        "-".into()
                    } else {
                        fmt_val(
                            Some(&serde_json::to_value(&areq.query).unwrap_or(Value::Null)),
                            120,
                        )
                    },
                    if breq.query.is_empty() {
                        "-".into()
                    } else {
                        fmt_val(
                            Some(&serde_json::to_value(&breq.query).unwrap_or(Value::Null)),
                            120,
                        )
                    }
                ));
            }
            if !json_eq_opt(&areq.body, &breq.body) {
                let ch = changed_fields(areq.body.as_ref(), breq.body.as_ref());
                if ch.is_empty() {
                    parts.push("body 变了".into());
                } else {
                    parts.push(format!("body 变化字段: {}", ch.join(", ")));
                }
            }
            drifts.push(Drift {
                step: aev.i,
                layer: "http".into(),
                code: "http_request".into(),
                structural: false,
                title: "HTTP 请求变了".into(),
                detail: format!("{}: {}", aev.label(), parts.join("; ")),
                a: Some(fmt_val(areq.body.as_ref(), 300)),
                b: Some(fmt_val(breq.body.as_ref(), 300)),
                context: context_lines(a, aev.i, context),
            });
            return;
        }

        drifts.push(Drift {
            step: bev.i,
            layer: "http".into(),
            code: "http_added".into(),
            structural: true,
            title: "多出 HTTP 请求".into(),
            detail: format!("本次运行多出 {} {}", breq.method, breq.path),
            a: None,
            b: Some(bev.summary()),
            context: Vec::new(),
        });
        return;
    }

    if let Some((_, aev)) = a_http
        .iter()
        .enumerate()
        .find(|(ai, _)| !consumed.contains(ai))
    {
        drifts.push(Drift {
            step: aev.i,
            layer: "http".into(),
            code: "http_missing".into(),
            structural: true,
            title: "录制中的 HTTP 请求未发生".into(),
            detail: format!("录制中的 {} 未发生", aev.label()),
            a: Some(aev.summary()),
            b: None,
            context: context_lines(a, aev.i, context),
        });
    }
}

// ---------------------------------------------------------------------------
// Report rendering
// ---------------------------------------------------------------------------

/// `第 4 步 tool call 参数变了` — the space appears only before Latin-leading titles.
pub fn step_phrase(step: usize, title: &str) -> String {
    let sep = if title
        .chars()
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false)
    {
        " "
    } else {
        ""
    };
    format!("第 {step} 步{sep}{title}")
}

impl DiffReport {
    pub fn same(&self) -> bool {
        self.drifts.is_empty()
    }

    pub fn structural(&self) -> bool {
        self.drifts.iter().any(|d| d.structural)
    }

    pub fn exit_code(&self) -> i32 {
        if self.same() {
            EXIT_SAME
        } else if self.structural() {
            EXIT_STRUCTURE_DRIFT
        } else {
            EXIT_OUTPUT_DRIFT
        }
    }

    /// `第 4 步 tool call 参数变了；第 7 步最终答案漂移`
    pub fn summary(&self) -> String {
        self.drifts
            .iter()
            .map(|d| step_phrase(d.step, &d.title))
            .collect::<Vec<_>>()
            .join("；")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "same": self.same(),
            "structural": self.structural(),
            "exit_code": self.exit_code(),
            "a": {"name": self.a_name, "steps": self.a_steps, "breakdown": self.a_breakdown},
            "b": {"name": self.b_name, "steps": self.b_steps, "breakdown": self.b_breakdown},
            "summary": self.summary(),
            "drifts": self.drifts.iter().map(|d| json!({
                "step": d.step,
                "layer": d.layer,
                "code": d.code,
                "title": d.title,
                "structural": d.structural,
                "detail": d.detail,
                "a": d.a,
                "b": d.b,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn render(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        lines.push(format!(
            "run A: {} ({} steps: {})",
            self.a_name, self.a_steps, self.a_breakdown
        ));
        lines.push(format!(
            "run B: {} ({} steps: {})",
            self.b_name, self.b_steps, self.b_breakdown
        ));
        lines.push(String::new());
        if self.same() {
            lines.push("runs are identical".to_string());
            lines.push("exit: 0 (identical)".to_string());
            return lines.join("\n");
        }
        lines.push(format!("summary: {}", self.summary()));
        lines.push(String::new());
        for d in &self.drifts {
            lines.push(format!("step {}  [{}]  {}", d.step, d.layer, d.title));
            lines.push(format!("  {}", d.detail));
            if let Some(av) = &d.a {
                lines.push(format!("  A: {av}"));
            }
            if let Some(bv) = &d.b {
                lines.push(format!("  B: {bv}"));
            }
            if !d.context.is_empty() {
                lines.push("  context:".to_string());
                for c in &d.context {
                    lines.push(format!("    {c}"));
                }
            }
            lines.push(String::new());
        }
        let code = self.exit_code();
        let label = if self.structural() {
            "structural drift"
        } else {
            "content drift"
        };
        lines.push(format!("exit: {code} ({label})"));
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp_req(i: usize, id: i64, method: &str, params: Value) -> Event {
        let mut e = Event::new("mcp", "request");
        e.i = i;
        e.ts_ms = i as f64;
        e.dir = Some("c2s".into());
        e.id = Some(json!(id));
        e.method = Some(method.into());
        e.params = Some(params);
        e
    }

    fn mcp_resp(i: usize, id: i64, for_method: &str, result: Value) -> Event {
        let mut e = Event::new("mcp", "response");
        e.i = i;
        e.ts_ms = i as f64;
        e.dir = Some("s2c".into());
        e.id = Some(json!(id));
        e.for_method = Some(for_method.into());
        e.payload = Some(json!({"result": result}));
        e
    }

    fn llm(i: usize, input: Value, text: &str) -> Event {
        let mut e = Event::new("llm", "model");
        e.i = i;
        e.ts_ms = i as f64;
        e.name = Some("claude-sonnet-4-5".into());
        e.input = Some(input);
        e.output = Some(json!({"text": text, "stop_reason": "end_turn"}));
        e
    }

    fn http_ev(
        i: usize,
        method: &str,
        path: &str,
        body: Value,
        status: u16,
        rbody: Value,
    ) -> Event {
        let mut e = Event::new("http", "exchange");
        e.i = i;
        e.ts_ms = i as f64;
        e.name = Some(format!("{method} {path}"));
        e.request = Some(HttpRequest {
            method: method.into(),
            path: path.into(),
            query: std::collections::BTreeMap::new(),
            headers: std::collections::BTreeMap::new(),
            body: Some(body),
            body_encoding: "json".into(),
        });
        e.response = Some(HttpResponse {
            status,
            headers: std::collections::BTreeMap::new(),
            body: Some(rbody),
            body_encoding: "json".into(),
        });
        e
    }

    fn run(name: &str, events: Vec<Event>) -> Run {
        Run {
            dir: None,
            name: name.into(),
            meta: json!({}),
            events,
            source: SourceFormat::Unified,
        }
    }

    fn spec_pair() -> (Run, Run) {
        let make = |tool_query: &str, final_text: &str| {
            vec![
                mcp_req(0, 1, "initialize", json!({"protocolVersion": "2025-06-18"})),
                mcp_resp(
                    1,
                    1,
                    "initialize",
                    json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
                ),
                mcp_req(2, 2, "tools/list", json!({})),
                mcp_resp(3, 2, "tools/list", json!({"tools": [{"name": "search"}]})),
                mcp_req(
                    4,
                    3,
                    "tools/call",
                    json!({"name": "search", "arguments": {"query": tool_query}}),
                ),
                mcp_resp(
                    5,
                    3,
                    "tools/call",
                    json!({"content": [{"type": "text", "text": "3.50"}]}),
                ),
                llm(
                    6,
                    json!({"messages": [{"role": "user", "content": "what is the price?"}]}),
                    "Let me look.",
                ),
                llm(
                    7,
                    json!({"messages": [{"role": "user", "content": "so?"}]}),
                    final_text,
                ),
            ]
        };
        (
            run("demo-stable", make("price", "The price is $3.50.")),
            run("demo-drift", make("pricing", "The price is $4.00.")),
        )
    }

    #[test]
    fn spec_summary_tool_call_args_then_final_answer() {
        let (a, b) = spec_pair();
        let report = diff_runs(&a, &b, 2);
        assert!(!report.same());
        assert_eq!(report.exit_code(), 1);
        assert!(!report.structural());
        assert_eq!(report.drifts.len(), 2);
        assert_eq!(report.drifts[0].step, 4);
        assert_eq!(report.drifts[0].layer, "mcp");
        assert_eq!(report.drifts[0].code, "tool_call_args");
        assert_eq!(report.drifts[0].title, "tool call 参数变了");
        assert_eq!(report.drifts[1].step, 7);
        assert_eq!(report.drifts[1].layer, "llm");
        assert_eq!(report.drifts[1].code, "final_answer");
        assert_eq!(
            report.summary(),
            "第 4 步 tool call 参数变了；第 7 步最终答案漂移"
        );
    }

    #[test]
    fn identical_runs_are_same() {
        let (a, _) = spec_pair();
        let (b, _) = spec_pair();
        let report = diff_runs(&a, &b, 2);
        assert!(report.same());
        assert_eq!(report.exit_code(), 0);
        assert_eq!(report.summary(), "");
        assert!(report.render().contains("runs are identical"));
    }

    #[test]
    fn extra_llm_step_is_structural() {
        let (a, _) = spec_pair();
        let mut events = a.events.clone();
        events.push(llm(8, json!({"messages": []}), "one more"));
        let b = run("b", events);
        let report = diff_runs(&a, &b, 2);
        assert_eq!(report.exit_code(), 2);
        assert_eq!(report.drifts[0].code, "step_added");
        assert_eq!(report.drifts[0].title, "多出 LLM 调用");
    }

    #[test]
    fn mcp_result_change_is_reported() {
        let (a, _) = spec_pair();
        let mut events = a.events.clone();
        events[5] = mcp_resp(
            5,
            3,
            "tools/call",
            json!({"content": [{"type": "text", "text": "4.00"}]}),
        );
        let b = run("b", events);
        let report = diff_runs(&a, &b, 2);
        assert_eq!(report.exit_code(), 1);
        // the drift is anchored on the tools/call request step
        assert_eq!(report.drifts[0].step, 4);
        assert_eq!(report.drifts[0].title, "tool 结果变了");
        assert_eq!(report.drifts[0].code, "mcp_result");
    }

    #[test]
    fn recorded_mcp_call_never_made_is_structural() {
        let (a, _) = spec_pair();
        let b = run("b", a.events[..4].to_vec());
        let report = diff_runs(&a, &b, 2);
        assert!(report.structural());
        assert!(report
            .drifts
            .iter()
            .any(|d| d.code == "mcp_missing" && d.structural));
    }

    #[test]
    fn llm_input_change_non_final() {
        let (a, _) = spec_pair();
        let mut events = a.events.clone();
        events[6] = llm(
            6,
            json!({"messages": [{"role": "user", "content": "different prompt"}]}),
            "Let me look.",
        );
        let b = run("b", events);
        let report = diff_runs(&a, &b, 2);
        assert_eq!(report.drifts[0].step, 6);
        assert_eq!(report.drifts[0].code, "llm_input");
        assert_eq!(report.drifts[0].title, "LLM 请求变了");
    }

    #[test]
    fn http_request_and_response_drift() {
        let a = run(
            "a",
            vec![
                http_ev(
                    0,
                    "GET",
                    "/users",
                    json!(null),
                    200,
                    json!({"users": [1, 2]}),
                ),
                http_ev(
                    1,
                    "POST",
                    "/items",
                    json!({"name": "a"}),
                    201,
                    json!({"id": 1}),
                ),
            ],
        );
        let b = run(
            "b",
            vec![
                http_ev(
                    0,
                    "GET",
                    "/users",
                    json!(null),
                    200,
                    json!({"users": [1, 2, 3]}),
                ),
                http_ev(
                    1,
                    "POST",
                    "/items",
                    json!({"name": "b"}),
                    201,
                    json!({"id": 1}),
                ),
            ],
        );
        let report = diff_runs(&a, &b, 0);
        assert_eq!(report.exit_code(), 1);
        assert_eq!(report.drifts[0].code, "http_response");
        assert_eq!(report.drifts[0].step, 0);
        assert_eq!(report.drifts[0].title, "HTTP 响应变了");

        // request body drift only
        let c = run(
            "c",
            vec![
                http_ev(
                    0,
                    "GET",
                    "/users",
                    json!(null),
                    200,
                    json!({"users": [1, 2]}),
                ),
                http_ev(
                    1,
                    "POST",
                    "/items",
                    json!({"name": "zzz"}),
                    201,
                    json!({"id": 1}),
                ),
            ],
        );
        let report2 = diff_runs(&a, &c, 0);
        assert_eq!(report2.drifts[0].code, "http_request");
        assert_eq!(report2.drifts[0].step, 1);
        assert_eq!(report2.drifts[0].title, "HTTP 请求变了");
    }

    #[test]
    fn legacy_tool_layer_positional_diff() {
        let mk = |i: usize, out: f64, text: &str| {
            let mut tool = Event::new("tool", "tool");
            tool.i = i;
            tool.name = Some("compute_total".into());
            tool.input = Some(json!([3.5, 0.9]));
            tool.output = Some(json!(out));
            let mut model = Event::new("llm", "model");
            model.i = i + 1;
            model.name = Some("model.answer".into());
            model.output = Some(Value::String(text.into()));
            vec![tool, model]
        };
        let a = run("a", mk(0, 6.3, "you pay $6.30"));
        let b = run("b", mk(0, 5.6, "you pay $5.60"));
        let report = diff_runs(&a, &b, 2);
        assert_eq!(report.exit_code(), 1);
        assert_eq!(report.drifts[0].title, "tool 输出变了");
        assert_eq!(report.drifts[1].title, "最终答案漂移");
        assert_eq!(
            report.summary(),
            "第 0 步 tool 输出变了；第 1 步最终答案漂移"
        );
    }

    #[test]
    fn step_phrase_spacing() {
        assert_eq!(
            step_phrase(4, "tool call 参数变了"),
            "第 4 步 tool call 参数变了"
        );
        assert_eq!(step_phrase(7, "最终答案漂移"), "第 7 步最终答案漂移");
    }
}
