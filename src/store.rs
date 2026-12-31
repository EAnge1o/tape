//! Run storage and format compatibility.
//!
//! New recordings live under `.tape/runs/<timestamp>-<name>/` in the unified
//! format (schema v2). The legacy tools' traces are read transparently:
//!
//! * `.tapedeck/runs/<stamp>-<name>/trace.jsonl`  (LLM-layer events, v = 1)
//! * `.mcptape/runs/<stamp>-<name>/trace.jsonl`   (MCP-layer events, v = 1)
//! * `cassettes/*.yaml`                            (mocktape HTTP cassettes)
//!
//! `tape ls`, `tape diff`, `tape play` and `tape ci` all resolve names across
//! those roots, so old recordings keep working without conversion.

use crate::llm;
use crate::model::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_RUNS_ROOT: &str = ".tape/runs";
pub const LEGACY_TAPEDECK_ROOT: &str = ".tapedeck/runs";
pub const LEGACY_MCPTAPE_ROOT: &str = ".mcptape/runs";
pub const MOCKTAPE_CASSETTES_DIR: &str = "cassettes";

/// Storage roots. `unified` is where new recordings are written (`--root`
/// overrides the default `.tape/runs`); legacy roots are always probed
/// relative to the current directory for read compatibility.
#[derive(Clone, Debug)]
pub struct Roots {
    pub unified: PathBuf,
}

impl Roots {
    pub fn new(root: Option<PathBuf>) -> Self {
        Roots {
            unified: root.unwrap_or_else(|| PathBuf::from(DEFAULT_RUNS_ROOT)),
        }
    }

    pub fn legacy_roots(&self) -> Vec<(PathBuf, SourceFormat)> {
        vec![
            (PathBuf::from(LEGACY_TAPEDECK_ROOT), SourceFormat::Tapedeck),
            (PathBuf::from(LEGACY_MCPTAPE_ROOT), SourceFormat::Mcptape),
        ]
    }
}

/// Extract the run name from `<YYYYMMDD>-<HHMMSS>[-<n>]-<name>`.
pub fn run_name_of(dir_name: &str) -> Option<&str> {
    let (date, rest) = dir_name.split_once('-')?;
    if date.len() != 8 || !date.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (time, mut rest) = rest.split_once('-')?;
    if time.len() != 6 || !time.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if let Some((n, after)) = rest.split_once('-') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            rest = after;
        }
    }
    if rest.is_empty() {
        None
    } else {
        Some(rest)
    }
}

pub fn sanitize_run_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let out: String = trimmed.chars().take(48).collect();
    if out.is_empty() {
        "session".to_string()
    } else {
        out
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix seconds → (year, month, day, hour, minute, second) in UTC.
/// (civil-from-days, Howard Hinnant's algorithm — avoids a datetime crate.)
fn utc_components(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if m <= 2 {
        y += 1;
    }
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    let s = rem % 60;
    (y, m, d, h, mi, s)
}

fn now_stamp() -> String {
    let (y, m, d, h, mi, s) = utc_components(now_secs());
    format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// `2026-12-31T12:15:00Z` (UTC)
pub fn now_rfc3339() -> String {
    let (y, m, d, h, mi, s) = utc_components(now_secs());
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

pub fn unix_ms_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

// ---------------------------------------------------------------------------
// Writing: incremental Recorder + one-shot save
// ---------------------------------------------------------------------------

struct RecState {
    file: File,
    next_i: usize,
    counts: BTreeMap<String, usize>,
    warnings: usize,
}

/// Crash-safe incremental writer: every event is appended and flushed the
/// moment it is recorded, so a killed session still leaves a usable trace.
pub struct Recorder {
    pub run_dir: PathBuf,
    pub name: String,
    origin: Instant,
    state: Mutex<RecState>,
    pub upstream: Option<String>,
    pub server_command: Option<Vec<String>>,
    meta_extra: Mutex<Map<String, Value>>,
}

impl Recorder {
    pub fn create(
        roots: &Roots,
        name: &str,
        upstream: Option<String>,
        server_command: Option<Vec<String>>,
    ) -> Result<Recorder, String> {
        let clean = sanitize_run_name(name);
        let stamp = now_stamp();
        let mut run_dir = roots.unified.join(format!("{stamp}-{clean}"));
        let mut n = 2;
        while run_dir.exists() {
            run_dir = roots.unified.join(format!("{stamp}-{n}-{clean}"));
            n += 1;
        }
        fs::create_dir_all(&run_dir)
            .map_err(|e| format!("cannot create run dir {}: {e}", run_dir.display()))?;
        let trace = run_dir.join("trace.jsonl");
        let file =
            File::create(&trace).map_err(|e| format!("cannot create {}: {e}", trace.display()))?;
        Ok(Recorder {
            run_dir,
            name: clean,
            origin: Instant::now(),
            state: Mutex::new(RecState {
                file,
                next_i: 0,
                counts: BTreeMap::new(),
                warnings: 0,
            }),
            upstream,
            server_command,
            meta_extra: Mutex::new(Map::new()),
        })
    }

    /// Assign step index + clock and append the event to `trace.jsonl`.
    /// Tracing must never break a live run: write errors only warn.
    pub fn record(&self, ev: Event) -> usize {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut ev = ev;
        if ev.ts_ms == 0.0 {
            ev.ts_ms = round3(self.origin.elapsed().as_secs_f64() * 1000.0);
        }
        ev.v = UNIFIED_VERSION;
        ev.i = st.next_i;
        st.next_i += 1;
        *st.counts.entry(ev.layer_str().to_string()).or_default() += 1;
        let i = ev.i;
        match serde_json::to_string(&ev) {
            Ok(line) => {
                if writeln!(st.file, "{line}").is_err() || st.file.flush().is_err() {
                    st.warnings += 1;
                    eprintln!("tape: warning: failed to append to trace.jsonl");
                }
            }
            Err(e) => {
                st.warnings += 1;
                eprintln!("tape: warning: cannot serialize event: {e}");
            }
        }
        i
    }

    pub fn warn(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.warnings += 1;
    }

    pub fn set_meta(&self, key: &str, value: Value) {
        let mut m = self.meta_extra.lock().unwrap_or_else(|p| p.into_inner());
        m.insert(key.to_string(), value);
    }

    pub fn event_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).next_i
    }

    pub fn layer_counts(&self) -> BTreeMap<String, usize> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .counts
            .clone()
    }

    /// Write `meta.json` and return the run directory.
    pub fn finish(&self) -> PathBuf {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let counts = st.counts.clone();
        let events = st.next_i;
        let warnings = st.warnings;
        drop(st);

        let layers: Vec<&str> = ["llm", "mcp", "http", "tool", "mark"]
            .into_iter()
            .filter(|l| counts.get(*l).copied().unwrap_or(0) > 0)
            .collect();

        let mut meta = Map::new();
        meta.insert("schema".into(), json!(UNIFIED_VERSION));
        meta.insert("tape_version".into(), json!(env!("CARGO_PKG_VERSION")));
        meta.insert("name".into(), json!(self.name));
        meta.insert("recorded_at".into(), json!(now_rfc3339()));
        meta.insert("host".into(), json!(hostname()));
        meta.insert("layers".into(), json!(layers));
        meta.insert("events".into(), json!(events));
        meta.insert("counts".into(), json!(counts));
        meta.insert("warnings".into(), json!(warnings));
        if let Some(u) = &self.upstream {
            meta.insert("upstream".into(), json!(u));
        }
        if let Some(c) = &self.server_command {
            meta.insert("server_command".into(), json!(c));
        }
        {
            let extra = self.meta_extra.lock().unwrap_or_else(|p| p.into_inner());
            for (k, v) in extra.iter() {
                meta.insert(k.clone(), v.clone());
            }
        }
        let meta_path = self.run_dir.join("meta.json");
        if let Err(e) = fs::write(
            &meta_path,
            serde_json::to_string_pretty(&Value::Object(meta)).unwrap_or_default(),
        ) {
            eprintln!("tape: warning: cannot write {}: {e}", meta_path.display());
        }
        self.run_dir.clone()
    }
}

/// Write a complete run (events + meta) under `root`, e.g. the observed trace
/// captured by `tape ci`. Returns the run directory.
pub fn save_run(
    root: &Path,
    name: &str,
    events: &[Event],
    meta_extra: Map<String, Value>,
) -> Result<PathBuf, String> {
    let clean = sanitize_run_name(name);
    let stamp = now_stamp();
    let mut run_dir = root.join(format!("{stamp}-{clean}"));
    let mut n = 2;
    while run_dir.exists() {
        run_dir = root.join(format!("{stamp}-{n}-{clean}"));
        n += 1;
    }
    fs::create_dir_all(&run_dir)
        .map_err(|e| format!("cannot create run dir {}: {e}", run_dir.display()))?;

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut trace = String::new();
    for (idx, ev) in events.iter().enumerate() {
        let mut ev = ev.clone();
        ev.v = UNIFIED_VERSION;
        ev.i = idx;
        *counts.entry(ev.layer_str().to_string()).or_default() += 1;
        trace.push_str(&serde_json::to_string(&ev).map_err(|e| e.to_string())?);
        trace.push('\n');
    }
    fs::write(run_dir.join("trace.jsonl"), trace)
        .map_err(|e| format!("cannot write trace.jsonl: {e}"))?;

    let layers: Vec<&str> = ["llm", "mcp", "http", "tool", "mark"]
        .into_iter()
        .filter(|l| counts.get(*l).copied().unwrap_or(0) > 0)
        .collect();
    let mut meta = Map::new();
    meta.insert("schema".into(), json!(UNIFIED_VERSION));
    meta.insert("tape_version".into(), json!(env!("CARGO_PKG_VERSION")));
    meta.insert("name".into(), json!(clean));
    meta.insert("recorded_at".into(), json!(now_rfc3339()));
    meta.insert("host".into(), json!(hostname()));
    meta.insert("layers".into(), json!(layers));
    meta.insert("events".into(), json!(events.len()));
    meta.insert("counts".into(), json!(counts));
    for (k, v) in meta_extra {
        meta.insert(k, v);
    }
    fs::write(
        run_dir.join("meta.json"),
        serde_json::to_string_pretty(&Value::Object(meta)).unwrap_or_default(),
    )
    .map_err(|e| format!("cannot write meta.json: {e}"))?;
    Ok(run_dir)
}

/// Append one observed event (unified JSON line) to a `TAPE_OBSERVE_FILE`.
/// Used by `tape play` child processes to report what the replayed agent
/// actually did back to `tape ci`.
pub fn append_observed(path: &Path, ev: &Event) {
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(ev) {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

/// If `TAPE_OBSERVE_FILE` is set, return a callback that appends every
/// observed HTTP/LLM event there (used by `tape play --listen`).
pub fn env_observed_callback() -> Option<crate::http::ObservedCallback> {
    let raw = std::env::var("TAPE_OBSERVE_FILE").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    Some(std::sync::Arc::new(move |ev: Event| {
        append_observed(&path, &ev);
    }))
}

/// Read an observed-trace JSONL file written by `tape play` children.
pub fn read_observed_file(path: &Path) -> Vec<Event> {
    let mut out = Vec::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(mut ev) = serde_json::from_str::<Event>(line) {
            ev.v = UNIFIED_VERSION;
            out.push(ev);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Reading: unified + legacy formats
// ---------------------------------------------------------------------------

fn read_jsonl(path: &Path) -> Result<Vec<Value>, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (ln, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => out.push(v),
            Err(e) => return Err(format!("{}:{}: invalid JSON ({e})", path.display(), ln + 1)),
        }
    }
    Ok(out)
}

/// Detect which format a trace file is in from its first event.
pub fn detect_format(values: &[Value]) -> SourceFormat {
    let Some(first) = values.first() else {
        return SourceFormat::Unified;
    };
    if first.get("layer").is_some() {
        SourceFormat::Unified
    } else if first.get("dir").is_some() {
        SourceFormat::Mcptape
    } else {
        SourceFormat::Tapedeck
    }
}

fn opt_value(v: Option<&Value>) -> Option<Value> {
    match v {
        None | Some(Value::Null) => None,
        Some(other) => Some(other.clone()),
    }
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

/// Legacy tapedeck event → unified event (kind model → layer llm, etc.).
fn tapedeck_event(d: &Value, idx: usize) -> Event {
    let kind = str_field(d, "kind").unwrap_or_else(|| "model".to_string());
    let layer = match kind.as_str() {
        "tool" => "tool",
        "mark" => "mark",
        _ => "llm",
    };
    let i = d.get("i").and_then(|v| v.as_u64()).unwrap_or(idx as u64) as usize;
    Event {
        v: UNIFIED_VERSION,
        i,
        layer: layer.to_string(),
        kind,
        name: str_field(d, "name"),
        // legacy tapedeck has no timestamps; keep the step order on the clock
        ts_ms: i as f64,
        wall_ms: d.get("wall_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
        input: opt_value(d.get("input")),
        output: opt_value(d.get("output")),
        error: str_field(d, "error"),
        usage: opt_value(d.get("usage")),
        ..Default::default()
    }
}

/// Legacy mcptape event → unified MCP event.
fn mcptape_event(d: &Value, idx: usize) -> Event {
    let i = d.get("i").and_then(|v| v.as_u64()).unwrap_or(idx as u64) as usize;
    Event {
        v: UNIFIED_VERSION,
        i,
        layer: "mcp".to_string(),
        kind: str_field(d, "kind").unwrap_or_default(),
        ts_ms: i as f64,
        wall_ms: d.get("wall_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
        dir: str_field(d, "dir"),
        id: opt_value(d.get("id")),
        method: str_field(d, "method"),
        params: opt_value(d.get("params")),
        payload: opt_value(d.get("payload")),
        for_method: str_field(d, "for_method"),
        for_params: opt_value(d.get("for_params")),
        ..Default::default()
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn loose_string_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(m)) = v {
        for (k, val) in m {
            out.insert(k.clone(), value_to_string(val));
        }
    }
    out
}

fn guess_encoding(body: &Option<Value>) -> String {
    match body {
        None | Some(Value::Null) => "none".to_string(),
        Some(Value::String(_)) => "text".to_string(),
        Some(_) => "json".to_string(),
    }
}

/// Load a mocktape YAML cassette into unified events.
pub fn load_mocktape_cassette(path: &Path) -> Result<Run, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let doc: Value = serde_yaml_ng::from_str(&text)
        .map_err(|e| format!("{}: invalid YAML ({e})", path.display()))?;
    let interactions = doc
        .get("interactions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            format!(
                "{}: not a mocktape cassette (no interactions)",
                path.display()
            )
        })?;

    let mut events = Vec::new();
    for (idx, it) in interactions.iter().enumerate() {
        let req = it.get("request").cloned().unwrap_or(Value::Null);
        let resp = it.get("response").cloned().unwrap_or(Value::Null);
        let method = req
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_uppercase();
        let req_body = opt_value(req.get("body"));
        let req_enc = req
            .get("bodyEncoding")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| guess_encoding(&req_body));
        let resp_body = opt_value(resp.get("body"));
        let resp_enc = resp
            .get("bodyEncoding")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| guess_encoding(&resp_body));
        let http_req = HttpRequest {
            method: method.clone(),
            path: req
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("/")
                .to_string(),
            query: loose_string_map(req.get("query")),
            headers: loose_string_map(req.get("headers")),
            body: req_body,
            body_encoding: req_enc,
        };
        let http_resp = HttpResponse {
            status: resp.get("status").and_then(|v| v.as_u64()).unwrap_or(200) as u16,
            headers: loose_string_map(resp.get("headers")),
            body: resp_body,
            body_encoding: resp_enc,
        };
        let mut ev = llm::event_from_exchange(0.0, 0.0, &http_req, &http_resp, idx as f64);
        ev.i = idx;
        events.push(ev);
    }

    let mut meta = Map::new();
    meta.insert("schema".into(), json!(UNIFIED_VERSION));
    meta.insert(
        "name".into(),
        json!(path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("cassette")),
    );
    if let Some(r) = doc.get("recordedAt") {
        meta.insert("recorded_at".into(), json!(value_to_string(r)));
    }
    if let Some(u) = doc.get("upstream") {
        meta.insert("upstream".into(), json!(value_to_string(u)));
    }
    meta.insert("source_format".into(), json!("mocktape"));

    Ok(Run {
        dir: Some(path.to_path_buf()),
        name: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("cassette")
            .to_string(),
        meta: Value::Object(meta),
        events,
        source: SourceFormat::Mocktape,
    })
}

/// Load a run from a directory (`trace.jsonl` + optional `meta.json`) or a
/// mocktape YAML cassette file. The format is auto-detected.
pub fn load_run_path(path: &Path) -> Result<Run, String> {
    if path.is_file() {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "yaml" || ext == "yml" {
            return load_mocktape_cassette(path);
        }
        return Err(format!(
            "{}: not a run directory or .yaml cassette",
            path.display()
        ));
    }
    let trace_path = path.join("trace.jsonl");
    if !trace_path.exists() {
        return Err(format!("{} does not exist", trace_path.display()));
    }
    let values = read_jsonl(&trace_path)?;
    let format = detect_format(&values);

    let events: Vec<Event> = match format {
        SourceFormat::Unified => {
            let mut out = Vec::with_capacity(values.len());
            for (idx, v) in values.into_iter().enumerate() {
                let mut ev: Event = serde_json::from_value(v)
                    .map_err(|e| format!("{}: invalid unified event: {e}", trace_path.display()))?;
                ev.v = UNIFIED_VERSION;
                ev.i = idx;
                if ev.ts_ms == 0.0 && idx > 0 {
                    // preserve clock monotonicity even if an event lacks ts_ms
                    ev.ts_ms = out.last().map(|p: &Event| p.ts_ms).unwrap_or(0.0);
                }
                out.push(ev);
            }
            out
        }
        SourceFormat::Tapedeck => values
            .iter()
            .enumerate()
            .map(|(idx, v)| tapedeck_event(v, idx))
            .collect(),
        SourceFormat::Mcptape => values
            .iter()
            .enumerate()
            .map(|(idx, v)| mcptape_event(v, idx))
            .collect(),
        SourceFormat::Mocktape => unreachable!("mocktape is a file, handled above"),
    };

    let meta_path = path.join("meta.json");
    let meta: Value = if meta_path.exists() {
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap_or_default())
            .unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };

    let dir_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("run")
        .to_string();
    let name = meta
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| run_name_of(&dir_name).map(|s| s.to_string()))
        .unwrap_or_else(|| dir_name.clone());

    Ok(Run {
        dir: Some(path.to_path_buf()),
        name,
        meta,
        events,
        source: format,
    })
}

// ---------------------------------------------------------------------------
// Resolution + listing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RunEntry {
    pub path: PathBuf,
    pub dir_name: String,
    pub format: SourceFormat,
}

fn dir_matches_ref(dir_name: &str, ref_: &str) -> bool {
    dir_name.starts_with(ref_)
        || run_name_of(dir_name)
            .map(|n| n.starts_with(ref_))
            .unwrap_or(false)
}

pub fn list_entries(roots: &Roots) -> Vec<RunEntry> {
    let mut out = Vec::new();
    let scan_dir = |root: &Path, format: SourceFormat, out: &mut Vec<RunEntry>| {
        let Ok(rd) = fs::read_dir(root) else {
            return;
        };
        let mut found: Vec<(SystemTime, RunEntry)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("trace.jsonl").exists() {
                let dir_name = entry.file_name().to_string_lossy().to_string();
                let mtime = fs::metadata(path.join("trace.jsonl"))
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                found.push((
                    mtime,
                    RunEntry {
                        path,
                        dir_name,
                        format,
                    },
                ));
            }
        }
        found.sort_by_key(|a| std::cmp::Reverse(a.0));
        out.extend(found.into_iter().map(|(_, e)| e));
    };

    scan_dir(&roots.unified, SourceFormat::Unified, &mut out);
    for (root, format) in roots.legacy_roots() {
        scan_dir(&root, format, &mut out);
    }
    // mocktape cassettes
    let cassettes = Path::new(MOCKTAPE_CASSETTES_DIR);
    if let Ok(rd) = fs::read_dir(cassettes) {
        let mut files: Vec<(SystemTime, RunEntry)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if path.is_file() && (ext == "yaml" || ext == "yml") {
                let mtime = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                files.push((
                    mtime,
                    RunEntry {
                        dir_name: path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("cassette")
                            .to_string(),
                        path,
                        format: SourceFormat::Mocktape,
                    },
                ));
            }
        }
        files.sort_by_key(|a| std::cmp::Reverse(a.0));
        out.extend(files.into_iter().map(|(_, e)| e));
    }
    out
}

/// Resolve a run reference: an explicit path to a run dir / `.yaml` cassette,
/// a full directory name, or a unique prefix of either the directory name or
/// the embedded run name. Searches the unified root plus the legacy roots.
pub fn resolve_ref(roots: &Roots, ref_: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(ref_);
    if candidate.is_dir() && candidate.join("trace.jsonl").exists() {
        return Ok(candidate.to_path_buf());
    }
    if candidate.is_file() {
        let ext = candidate
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "yaml" || ext == "yml" {
            return Ok(candidate.to_path_buf());
        }
    }

    let entries = list_entries(roots);
    let matches: Vec<&RunEntry> = entries
        .iter()
        .filter(|e| dir_matches_ref(&e.dir_name, ref_))
        .collect();
    match matches.len() {
        0 => Err(format!(
            "no run matches {ref_:?} under {} or legacy roots (.tapedeck/runs, .mcptape/runs, cassettes/) — found {} run(s)",
            roots.unified.display(),
            entries.len()
        )),
        1 => Ok(matches[0].path.clone()),
        _ => {
            // Several recordings share this name: newest wins, but say so.
            eprintln!(
                "tape: {} runs match {ref_:?}; using the most recent: {} [{}] (pass a full path to pick another)",
                matches.len(),
                matches[0].path.display(),
                matches[0].format.label()
            );
            Ok(matches[0].path.clone())
        }
    }
}

pub fn load_ref(roots: &Roots, ref_: &str) -> Result<Run, String> {
    let path = resolve_ref(roots, ref_)?;
    load_run_path(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_name_of_strips_timestamp() {
        assert_eq!(run_name_of("20261231-201500-demo"), Some("demo"));
        assert_eq!(run_name_of("20261231-201500-2-demo"), Some("demo"));
        assert_eq!(run_name_of("20261231-201500-my-run-2"), Some("my-run-2"));
        assert_eq!(run_name_of("not-a-run"), None);
        assert_eq!(run_name_of("20261231-201500-"), None);
    }

    #[test]
    fn sanitize_name_keeps_safe_chars() {
        assert_eq!(sanitize_run_name("my run/v2"), "my-run-v2");
        assert_eq!(sanitize_run_name("???"), "session");
        assert_eq!(sanitize_run_name("ok_name-1.0"), "ok_name-1.0");
    }

    #[test]
    fn utc_conversion_matches_known_epochs() {
        assert_eq!(utc_components(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_components(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(utc_components(1_767_225_600), (2026, 1, 1, 0, 0, 0));
    }
}
