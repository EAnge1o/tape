//! MCP layer: JSON-RPC over stdio.
//!
//! Recording (`tape rec NAME -- <server command>`): a transparent proxy. The
//! client talks to our stdin/stdout, we spawn the real server and pump
//! newline-delimited JSON-RPC both ways unchanged, filing every message:
//!
//! * `request` — a JSON-RPC request with `params` verbatim;
//! * `response` — the raw `{"result" …}` / `{"error" …}` payload plus an echo
//!   of the request it answers (`for_method`, `for_params`);
//! * `notification` — either direction.
//!
//! Replay (`tape play RUN` over stdio): we *are* the server. Requests are
//! matched **by content, not position** — the earliest unconsumed recorded
//! exchange with the same method and JSON-equal params — because MCP clients
//! pipeline tool calls in parallel. `initialize` is matched leniently.
//!
//! Exit codes (same CI contract as the legacy tools): 0 clean replay,
//! 1 content drift (a call matched nothing), 2 structural (unreached recorded
//! exchanges, or a recording that cannot be replayed).
//!
//! Everything human-readable goes to stderr; stdout is the wire.

use crate::model::*;
use crate::store::{self, Recorder};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DRIFT_CODE: i64 = -32000;

fn id_key(id: Option<&Value>) -> String {
    match id {
        Some(v) => serde_json::to_string(v).unwrap_or_default(),
        None => "null".to_string(),
    }
}

/// (kind, method) of a parsed JSON-RPC message:
/// request = method + id · notification = method, no id · response = id only.
fn classify(msg: &Value) -> (&'static str, Option<String>) {
    let method = msg
        .get("method")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());
    match method {
        Some(m) => {
            let has_id = matches!(msg.get("id"), Some(v) if !v.is_null());
            if has_id {
                ("request", Some(m))
            } else {
                ("notification", Some(m))
            }
        }
        None => ("response", None),
    }
}

fn payload_of(msg: &Value) -> Value {
    let mut m = Map::new();
    for k in ["result", "error"] {
        if let Some(v) = msg.get(k) {
            m.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(m)
}

fn strip_eol(buf: &mut Vec<u8>) {
    while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
        buf.pop();
    }
}

fn write_line<W: Write>(out: &mut W, line: &[u8]) -> std::io::Result<()> {
    out.write_all(line)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Spawn a server command (with a Windows `.cmd` shim fallback).
pub fn spawn_command(command: &[String]) -> Result<Child, String> {
    if command.is_empty() {
        return Err("no command given after --".to_string());
    }
    let build = |program: &str, args: &[String]| {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        cmd
    };
    match build(&command[0], &command[1..]).spawn() {
        Ok(child) => Ok(child),
        Err(first_err) => {
            #[cfg(windows)]
            {
                // e.g. `npx` resolves to npx.cmd, which Command cannot exec directly
                if !command[0].contains('.')
                    || command[0].ends_with(".cmd")
                    || command[0].ends_with(".bat")
                {
                    let mut args: Vec<String> = vec!["/C".to_string()];
                    args.extend(command.iter().cloned());
                    return build("cmd", &args).spawn().map_err(|e| {
                        format!(
                            "cannot spawn {:?}: {first_err} (cmd /C fallback: {e})",
                            command[0]
                        )
                    });
                }
            }
            Err(format!("cannot spawn {:?}: {first_err}", command[0]))
        }
    }
}

fn wait_child(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    return child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return child.wait().ok(),
        }
    }
}

// ---------------------------------------------------------------------------
// REC: transparent stdio proxy
// ---------------------------------------------------------------------------

struct PendingC2s {
    method: String,
    params: Value,
    started: Instant,
}

struct McpRecState {
    pending_c2s: Mutex<HashMap<String, PendingC2s>>,
    pending_s2c: Mutex<HashMap<String, (String, Value)>>,
}

fn record_c2s(rec: &Recorder, st: &McpRecState, msg: &Value) {
    let (kind, method) = classify(msg);
    let id = msg.get("id").cloned();
    match kind {
        "request" => {
            let m = method.unwrap_or_default();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            if m == "initialize" {
                if let Some(ci) = params.get("clientInfo") {
                    rec.set_meta("client_info", ci.clone());
                }
            }
            st.pending_c2s
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(
                    id_key(id.as_ref()),
                    PendingC2s {
                        method: m.clone(),
                        params: params.clone(),
                        started: Instant::now(),
                    },
                );
            let mut ev = Event::new("mcp", "request");
            ev.dir = Some("c2s".into());
            ev.method = Some(m);
            ev.id = id;
            ev.params = Some(params);
            rec.record(ev);
        }
        "response" => {
            let origin = st
                .pending_s2c
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id_key(id.as_ref()));
            let mut ev = Event::new("mcp", "response");
            ev.dir = Some("c2s".into());
            ev.id = id;
            ev.payload = Some(payload_of(msg));
            if let Some((m, p)) = origin {
                ev.for_method = Some(m);
                ev.for_params = Some(p);
            }
            rec.record(ev);
        }
        _ => {
            let mut ev = Event::new("mcp", "notification");
            ev.dir = Some("c2s".into());
            ev.method = method;
            ev.params = msg.get("params").cloned();
            rec.record(ev);
        }
    }
}

fn record_s2c(rec: &Recorder, st: &McpRecState, msg: &Value) {
    let (kind, method) = classify(msg);
    let id = msg.get("id").cloned();
    match kind {
        "response" => {
            let origin = st
                .pending_c2s
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id_key(id.as_ref()));
            let mut ev = Event::new("mcp", "response");
            ev.dir = Some("s2c".into());
            ev.id = id;
            ev.payload = Some(payload_of(msg));
            if let Some(origin) = origin {
                if origin.method == "initialize" {
                    if let Some(result) = msg.get("result") {
                        if let Some(pv) = result.get("protocolVersion") {
                            rec.set_meta("protocol_version", pv.clone());
                        }
                        if let Some(si) = result.get("serverInfo") {
                            rec.set_meta("server_info", si.clone());
                        }
                    }
                }
                ev.for_method = Some(origin.method);
                ev.for_params = Some(origin.params);
                ev.wall_ms = round3(origin.started.elapsed().as_secs_f64() * 1000.0);
            }
            rec.record(ev);
        }
        "request" => {
            // server -> client request (sampling, elicitation, ...): passed through,
            // recorded, but replay cannot impersonate the client side of it.
            let m = method.unwrap_or_default();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            st.pending_s2c
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id_key(id.as_ref()), (m.clone(), params.clone()));
            let mut ev = Event::new("mcp", "request");
            ev.dir = Some("s2c".into());
            ev.method = Some(m);
            ev.id = id;
            ev.params = Some(params);
            rec.record(ev);
        }
        _ => {
            let mut ev = Event::new("mcp", "notification");
            ev.dir = Some("s2c".into());
            ev.method = method;
            ev.params = msg.get("params").cloned();
            rec.record(ev);
        }
    }
}

/// Run the recording proxy: our stdin/stdout ⇄ child server.
/// Returns the child's exit code.
pub fn run_mcp_rec(rec: Arc<Recorder>, command: Vec<String>) -> Result<i32, String> {
    let mut child = spawn_command(&command)?;
    let child_stdin = child.stdin.take().ok_or("cannot take child stdin")?;
    let child_stdout = child.stdout.take().ok_or("cannot take child stdout")?;

    let state = Arc::new(McpRecState {
        pending_c2s: Mutex::new(HashMap::new()),
        pending_s2c: Mutex::new(HashMap::new()),
    });

    // server -> client pump (thread)
    let rec_s2c = rec.clone();
    let st_s2c = state.clone();
    let reader_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(child_stdout);
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let mut line = buf.clone();
            strip_eol(&mut line);
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            match serde_json::from_slice::<Value>(&line) {
                Ok(msg) if msg.is_object() => record_s2c(&rec_s2c, &st_s2c, &msg),
                Ok(_) => {}
                Err(_) => rec_s2c.warn(),
            }
            if write_line(&mut out, &line).is_err() {
                break;
            }
        }
    });

    // client -> server pump (main thread)
    {
        let mut child_in = child_stdin;
        let stdin = std::io::stdin();
        let mut stdin_lock = stdin.lock();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            match stdin_lock.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            strip_eol(&mut buf);
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            match serde_json::from_slice::<Value>(&buf) {
                Ok(msg) if msg.is_object() => record_c2s(&rec, &state, &msg),
                Ok(_) => {}
                Err(_) => rec.warn(),
            }
            if child_in.write_all(&buf).is_err()
                || child_in.write_all(b"\n").is_err()
                || child_in.flush().is_err()
            {
                break;
            }
        }
        // client half-closed: drop child stdin so the server sees EOF and exits
    }

    let status = wait_child(&mut child, Duration::from_secs(10));
    let _ = reader_handle.join();
    Ok(status.and_then(|s| s.code()).unwrap_or(1))
}

// ---------------------------------------------------------------------------
// PLAY: serve a recorded session over stdio
// ---------------------------------------------------------------------------

pub struct McpReplayOptions {
    pub lenient: bool,
    pub label: String,
    /// Observed trace file (TAPE_OBSERVE_FILE) — used by `tape ci`.
    pub observe_file: Option<PathBuf>,
}

struct Replayer<'a> {
    events: &'a [Event],
    request_indices: Vec<usize>,
    consumed: HashSet<usize>,
    emitted_notes: HashSet<usize>,
    lenient: bool,
    observe_file: Option<PathBuf>,
    served: usize,
    notifications: usize,
    drifts: Vec<String>,
}

impl<'a> Replayer<'a> {
    fn new(events: &'a [Event], opts: &McpReplayOptions) -> Self {
        let request_indices = events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.dir.as_deref() == Some("c2s") && e.kind == "request")
            .map(|(i, _)| i)
            .collect();
        Replayer {
            events,
            request_indices,
            consumed: HashSet::new(),
            emitted_notes: HashSet::new(),
            lenient: opts.lenient,
            observe_file: opts.observe_file.clone(),
            served: 0,
            notifications: 0,
            drifts: Vec::new(),
        }
    }

    fn response_of(&self, request_i: usize) -> Option<usize> {
        let req = &self.events[request_i];
        for (k, e) in self.events.iter().enumerate().skip(request_i + 1) {
            if e.dir.as_deref() == Some("s2c") && e.kind == "response" && e.id == req.id {
                return Some(k);
            }
        }
        None
    }

    fn match_request(&self, method: &str, params: Option<&Value>) -> Option<usize> {
        let params = params.unwrap_or(&Value::Null);
        for &j in &self.request_indices {
            if self.consumed.contains(&j) {
                continue;
            }
            let e = &self.events[j];
            if e.method.as_deref() != Some(method) {
                continue;
            }
            if method == "initialize" || e.params.as_ref().unwrap_or(&Value::Null) == params {
                return Some(j);
            }
        }
        None
    }

    fn observe(&self, ev: &Event) {
        if let Some(path) = &self.observe_file {
            store::append_observed(path, ev);
        }
    }

    fn observed_request(&self, msg: &Value, method: &str) -> Event {
        let mut ev = Event::new("mcp", "request");
        ev.dir = Some("c2s".into());
        ev.method = Some(method.to_string());
        ev.id = msg.get("id").cloned();
        ev.params = msg.get("params").cloned();
        ev.ts_unix_ms = Some(store::unix_ms_now());
        ev
    }

    fn observed_response(
        &self,
        incoming_id: Option<&Value>,
        method: &str,
        params: Option<&Value>,
        payload: &Value,
    ) -> Event {
        let mut ev = Event::new("mcp", "response");
        ev.dir = Some("s2c".into());
        ev.id = incoming_id.cloned();
        ev.payload = Some(payload.clone());
        ev.for_method = Some(method.to_string());
        ev.for_params = params.cloned();
        ev.ts_unix_ms = Some(store::unix_ms_now());
        ev
    }
}

/// Serve the recorded MCP session on our stdin/stdout. Returns the exit code.
pub fn run_mcp_play(events: &[Event], opts: &McpReplayOptions) -> i32 {
    let mcp_events: Vec<Event> = events
        .iter()
        .filter(|e| e.layer_str() == "mcp")
        .cloned()
        .collect();

    if mcp_events
        .iter()
        .any(|e| e.dir.as_deref() == Some("s2c") && e.kind == "request")
    {
        eprintln!(
            "tape: this recording contains server-initiated requests (sampling / elicitation / roots); \
             replay cannot impersonate the client side of those. Use `tape diff` on such recordings."
        );
        return 2;
    }

    let mut rp = Replayer::new(&mcp_events, opts);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    let mut lines = stdin.lock();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match lines.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        strip_eol(&mut buf);
        if buf.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        if !msg.is_object() {
            continue;
        }
        let (kind, method) = classify(&msg);
        if kind == "notification" {
            continue; // client-side notices need no tape
        }
        if kind == "response" {
            eprintln!(
                "tape: ignoring client response -- recording has no server-initiated requests"
            );
            continue;
        }
        let method = method.unwrap_or_default();
        let params = msg.get("params").cloned();
        let incoming_id = msg.get("id").cloned();

        let mut j = rp.match_request(&method, params.as_ref());
        if j.is_none() && rp.lenient {
            j = rp
                .request_indices
                .iter()
                .copied()
                .find(|k| !rp.consumed.contains(k));
            if let Some(k) = j {
                eprintln!(
                    "tape: lenient -- serving {} for drifted {method}",
                    rp.events[k].method.clone().unwrap_or_default()
                );
            }
        }
        let Some(j) = j else {
            let detail = format!(
                "{method} params={}",
                truncate(&params.clone().unwrap_or(Value::Null).to_string(), 160)
            );
            rp.drifts.push(detail.clone());
            eprintln!("tape: replay drift -- no recorded exchange matches {detail}");
            let payload = json!({"error": {"code": DRIFT_CODE, "message": format!("tape replay drift: no recorded exchange matches {method}")}});
            rp.observe(&rp.observed_request(&msg, &method));
            rp.observe(&rp.observed_response(
                incoming_id.as_ref(),
                &method,
                params.as_ref(),
                &payload,
            ));
            let mut resp = Map::new();
            resp.insert("jsonrpc".into(), json!("2.0"));
            resp.insert("id".into(), incoming_id.unwrap_or(Value::Null));
            for (k, v) in payload.as_object().cloned().unwrap_or_default() {
                resp.insert(k, v);
            }
            let line = serde_json::to_string(&Value::Object(resp)).unwrap_or_default();
            let _ = write_line(&mut out, line.as_bytes());
            continue;
        };

        let response_i = rp.response_of(j);
        // emit every recorded server notification before the response first
        let upto = response_i.unwrap_or(j);
        for k in 0..upto.min(rp.events.len()) {
            if rp.emitted_notes.contains(&k) {
                continue;
            }
            let e = &rp.events[k];
            if e.dir.as_deref() == Some("s2c") && e.kind == "notification" {
                let note = json!({"jsonrpc": "2.0", "method": e.method, "params": e.params});
                let line = serde_json::to_string(&note).unwrap_or_default();
                let _ = write_line(&mut out, line.as_bytes());
                rp.emitted_notes.insert(k);
                rp.notifications += 1;
            }
        }
        let payload = response_i
            .and_then(|k| rp.events[k].payload.clone())
            .unwrap_or_else(|| json!({"result": null}));
        let mut resp = Map::new();
        resp.insert("jsonrpc".into(), json!("2.0"));
        resp.insert("id".into(), incoming_id.clone().unwrap_or(Value::Null));
        for (k, v) in payload.as_object().cloned().unwrap_or_default() {
            resp.insert(k, v);
        }
        let line = serde_json::to_string(&Value::Object(resp)).unwrap_or_default();
        let _ = write_line(&mut out, line.as_bytes());
        rp.consumed.insert(j);
        rp.served += 1;
        rp.observe(&rp.observed_request(&msg, &method));
        rp.observe(&rp.observed_response(incoming_id.as_ref(), &method, params.as_ref(), &payload));
    }

    // ---- finish: CI exit contract ----
    let unconsumed: Vec<usize> = rp
        .request_indices
        .iter()
        .copied()
        .filter(|j| !rp.consumed.contains(j))
        .collect();
    let code = if !rp.drifts.is_empty() {
        1
    } else if !unconsumed.is_empty() {
        let first = &rp.events[unconsumed[0]];
        eprintln!(
            "tape: {} recorded exchange(s) were never replayed, first: {}",
            unconsumed.len(),
            first.method.clone().unwrap_or_default()
        );
        2
    } else {
        0
    };
    eprintln!(
        "[replayed {:?}: served {} exchanges, {} notifications, {} drift(s), 0 live calls]",
        opts.label,
        rp.served,
        rp.notifications,
        rp.drifts.len()
    );
    code
}
