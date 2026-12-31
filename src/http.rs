//! HTTP layer: the recording reverse proxy and the offline replay server.
//!
//! Recording (`tape rec --listen ADDR --upstream URL`):
//! the agent points its base URL at the local proxy, which forwards every
//! request to the upstream, files the exchange on the tape (LLM endpoints are
//! classified into the `llm` layer, everything else into `http`) and returns
//! the upstream response untouched.
//!
//! Replay (`tape play RUN --listen ADDR`, and inside `tape ci`):
//! incoming requests are matched against recorded exchanges by
//! method + normalized path + canonical query + body fingerprint. A miss
//! serves the closest recorded exchange (or a 502 with `--strict`) and is
//! counted as drift. Every served exchange is also emitted as an observed
//! event so `tape ci` can diff what the current code actually did against the
//! baseline.

use crate::llm;
use crate::model::*;
use crate::store::{unix_ms_now, Recorder};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Header hygiene
// ---------------------------------------------------------------------------

/// Never written to the tape: secrets and per-connection noise.
const VOLATILE_REQ_HEADERS: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "accept-encoding",
    "date",
    "user-agent",
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "x-request-id",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "if-none-match",
    "if-modified-since",
];

/// Response headers that carry no contract and are dropped from the tape.
const VOLATILE_RESP_HEADERS: &[&str] = &[
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "date",
    "server",
    "set-cookie",
];

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-connection",
];

pub fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP.contains(&name)
}

pub fn filter_request_headers(pairs: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in pairs {
        let lk = k.to_ascii_lowercase();
        if VOLATILE_REQ_HEADERS.contains(&lk.as_str()) {
            continue;
        }
        out.insert(lk, v.clone());
    }
    out
}

pub fn filter_response_headers(pairs: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in pairs {
        let lk = k.to_ascii_lowercase();
        if VOLATILE_RESP_HEADERS.contains(&lk.as_str()) {
            continue;
        }
        out.insert(lk, v.clone());
    }
    out
}

/// Split `/path?query` into the path and a canonical query map (duplicate
/// keys are comma-joined, matching mocktape's convention).
pub fn parse_url(url: &str) -> (String, BTreeMap<String, String>, Option<String>) {
    let (path, raw_query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (url.to_string(), None),
    };
    let mut query: BTreeMap<String, String> = BTreeMap::new();
    if let Some(q) = &raw_query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query
                .entry(k.to_string())
                .and_modify(|old| {
                    old.push(',');
                    old.push_str(v);
                })
                .or_insert_with(|| v.to_string());
        }
    }
    (path, query, raw_query)
}

/// Canonical query string: keys sorted (BTreeMap order).
pub fn canonical_query(query: &BTreeMap<String, String>) -> String {
    query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Body fingerprint: canonical JSON (BTreeMap key order) or the raw text.
fn body_fingerprint(req: &HttpRequest) -> String {
    match (&req.body, req.body_encoding.as_str()) {
        (None, _) | (Some(Value::Null), _) => String::new(),
        (Some(Value::String(s)), "text") => format!("s:{s}"),
        (Some(v), "json") => serde_json::to_string(v).unwrap_or_default(),
        (Some(v), _) => serde_json::to_string(v).unwrap_or_default(),
    }
}

/// Exact-match key: method + normalized path + canonical query + body fingerprint.
pub fn request_key(req: &HttpRequest) -> String {
    format!(
        "{} {} {} {}",
        req.method.to_ascii_uppercase(),
        llm::normalize_path(&req.path),
        canonical_query(&req.query),
        body_fingerprint(req)
    )
}

/// Read body bytes from a tiny_http request.
fn read_body(request: &mut tiny_http::Request) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = request.as_reader().read_to_end(&mut buf);
    buf
}

fn header_pairs(request: &tiny_http::Request) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for h in request.headers() {
        pairs.push((
            h.field.as_str().as_str().to_ascii_lowercase(),
            h.value.as_str().to_string(),
        ));
    }
    pairs
}

fn header_value<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Turn an incoming request into the stored `HttpRequest` shape.
pub fn capture_request(
    method: &str,
    url: &str,
    pairs: &[(String, String)],
    raw_body: &[u8],
) -> HttpRequest {
    let (path, query, _) = parse_url(url);
    let ct = header_value(pairs, "content-type").unwrap_or("");
    let (body, body_encoding) = llm::encode_body(raw_body, ct);
    HttpRequest {
        method: method.to_ascii_uppercase(),
        path,
        query,
        headers: filter_request_headers(pairs),
        body,
        body_encoding,
    }
}

/// Send a response to the client with tiny_http, dropping hop-by-hop headers
/// (content-length is recomputed by the server).
pub fn respond(
    request: tiny_http::Request,
    status: u16,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) {
    let mut resp = tiny_http::Response::from_data(body).with_status_code(status);
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if is_hop_by_hop(&lk) {
            continue;
        }
        if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            resp = resp.with_header(h);
        }
    }
    let _ = request.respond(resp);
}

// ---------------------------------------------------------------------------
// Recording reverse proxy
// ---------------------------------------------------------------------------

fn build_upstream_url(upstream: &str, path: &str, raw_query: Option<&str>) -> String {
    let base = upstream.trim_end_matches('/');
    let p = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    match raw_query {
        Some(q) if !q.is_empty() => format!("{base}{p}?{q}"),
        _ => format!("{base}{p}"),
    }
}

pub fn handle_rec_http_request(
    rec: Arc<Recorder>,
    upstream: String,
    mut request: tiny_http::Request,
) {
    let started = Instant::now();
    let method = request.method().as_str().to_string();
    let url = request.url().to_string();
    let pairs = header_pairs(&request);
    let raw_body = read_body(&mut request);
    let (path, _, raw_query) = parse_url(&url);

    let target = build_upstream_url(&upstream, &path, raw_query.as_deref());
    let upstream_resp = match crate::upstream::forward(&method, &target, &pairs, &raw_body) {
        Ok(r) => r,
        Err(e) => {
            rec.warn();
            eprintln!("tape: upstream error for {method} {path}: {e}");
            let body = json!({"error": {"type": "tape_upstream_error", "message": e}}).to_string();
            let mut headers = BTreeMap::new();
            headers.insert("content-type".to_string(), "application/json".to_string());
            respond(request, 502, &headers, body.into_bytes());
            return;
        }
    };

    let status = upstream_resp.status;
    let mut resp_pairs: Vec<(String, String)> = Vec::new();
    // combine repeated headers (e.g. set-cookie) with ", "
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (name, value) in &upstream_resp.headers {
        let lk = name.to_ascii_lowercase();
        match seen.get(&lk) {
            Some(&idx) => {
                resp_pairs[idx].1.push_str(", ");
                resp_pairs[idx].1.push_str(value);
            }
            None => {
                seen.insert(lk.clone(), resp_pairs.len());
                resp_pairs.push((lk, value.clone()));
            }
        }
    }
    let resp_body = upstream_resp.body;
    let wall_ms = round3(started.elapsed().as_secs_f64() * 1000.0);

    // ---- store the exchange on the tape ----
    let stored_req = capture_request(&method, &url, &pairs, &raw_body);
    let ct = header_value(&resp_pairs, "content-type").unwrap_or("");
    let (rbody, renc) = llm::encode_body(&resp_body, ct);
    let stored_resp = HttpResponse {
        status,
        headers: filter_response_headers(&resp_pairs),
        body: rbody,
        body_encoding: renc,
    };
    let ev = llm::event_from_exchange(0.0, wall_ms, &stored_req, &stored_resp, 0.0);
    let layer = ev.layer.clone();
    let label = ev.label();
    let step = rec.record(ev);
    eprintln!(
        "tape: rec #{step} [{layer}] {} {} -> {status} ({wall_ms:.0}ms) {label}",
        method, path
    );

    // ---- relay the real response to the client ----
    let mut relay_headers: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &resp_pairs {
        let lk = k.to_ascii_lowercase();
        if is_hop_by_hop(&lk) {
            continue;
        }
        relay_headers.insert(lk, v.clone());
    }
    respond(request, status, &relay_headers, resp_body);
}

/// Serve the recording HTTP proxy on `addr` until `stop` is set.
/// Returns once in-flight requests have finished.
pub fn run_rec_http(
    addr: &str,
    upstream: &str,
    recorder: Arc<Recorder>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let server =
        tiny_http::Server::http(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    let actual = server
        .server_addr()
        .to_ip()
        .map(|a| a.to_string())
        .unwrap_or_else(|| addr.to_string());
    eprintln!("tape: recording HTTP proxy on http://{actual} -> {upstream}");

    let mut handlers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match server.recv_timeout(Duration::from_millis(80)) {
            Ok(Some(request)) => {
                let rec = recorder.clone();
                let upstream = upstream.to_string();
                handlers.push(thread::spawn(move || {
                    handle_rec_http_request(rec, upstream, request);
                }));
            }
            Ok(None) => {}
            Err(e) => {
                // A single client connection can hiccup (e.g. a port probe that closed
                // before sending a request); tiny_http reports it here. Keep serving.
                eprintln!("tape: HTTP proxy connection error: {e}");
            }
        }
        handlers.retain(|h| !h.is_finished());
    }
    for h in handlers {
        let _ = h.join();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Replay: matcher + server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ReplayInteraction {
    /// Baseline step number of the recorded exchange.
    pub step: usize,
    pub layer: String,
    pub request: HttpRequest,
    pub response: HttpResponse,
    pub key: String,
}

/// Collect every replayable HTTP exchange (llm + http layers) from a run.
pub fn interactions_from_run(run: &Run) -> Vec<ReplayInteraction> {
    let mut out = Vec::new();
    for ev in run.events.iter() {
        if let (Some(req), Some(resp)) = (&ev.request, &ev.response) {
            out.push(ReplayInteraction {
                step: ev.i,
                layer: ev.layer_str().to_string(),
                key: request_key(req),
                request: req.clone(),
                response: resp.clone(),
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    Exact,
    Repeated,
    MissClosest,
    MissNoMatch,
}

impl MatchKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchKind::Exact => "exact",
            MatchKind::Repeated => "repeated",
            MatchKind::MissClosest => "miss-closest",
            MatchKind::MissNoMatch => "miss",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReplayStats {
    pub requests: usize,
    /// exact matches served from an unconsumed recorded exchange
    pub served: usize,
    /// identical request served again after all matching exchanges were consumed
    pub repeated: usize,
    /// requests that matched no recorded exchange
    pub misses: usize,
    /// recorded exchanges that were never requested
    pub unconsumed: usize,
    pub drifts: Vec<String>,
}

impl ReplayStats {
    pub fn exit_code(&self) -> i32 {
        if !self.drifts.is_empty() || self.repeated > 0 || self.misses > 0 {
            1
        } else if self.unconsumed > 0 {
            2
        } else {
            0
        }
    }
}

/// Callback receiving every observed event (used by `tape ci` / TAPE_OBSERVE_FILE).
pub type ObservedCallback = Arc<dyn Fn(Event) + Send + Sync>;

pub struct ReplayState {
    pub interactions: Vec<ReplayInteraction>,
    pub consumed: Vec<bool>,
    pub stats: ReplayStats,
    pub strict: bool,
    pub observed: Option<ObservedCallback>,
}

impl ReplayState {
    pub fn new(
        interactions: Vec<ReplayInteraction>,
        strict: bool,
        observed: Option<ObservedCallback>,
    ) -> Self {
        let consumed = vec![false; interactions.len()];
        ReplayState {
            interactions,
            consumed,
            stats: ReplayStats::default(),
            strict,
            observed,
        }
    }

    fn closest(&self, incoming: &HttpRequest) -> Option<usize> {
        let mut best: Option<(f64, usize)> = None;
        for (idx, inter) in self.interactions.iter().enumerate() {
            let score = similarity(incoming, &inter.request);
            if score <= 0.0 {
                continue;
            }
            match best {
                Some((s, _)) if s >= score => {}
                _ => best = Some((score, idx)),
            }
        }
        best.map(|(_, idx)| idx)
    }

    /// Resolve one incoming request to the response that should be served.
    /// Also updates stats and emits the observed event.
    pub fn resolve(&mut self, incoming: &HttpRequest) -> (HttpResponse, MatchKind, Option<usize>) {
        self.stats.requests += 1;
        let key = request_key(incoming);
        let method = incoming.method.clone();
        let path = llm::normalize_path(&incoming.path);

        let exact = (0..self.interactions.len())
            .find(|&i| !self.consumed[i] && self.interactions[i].key == key);
        let (response, kind, matched_step) = if let Some(i) = exact {
            self.consumed[i] = true;
            self.stats.served += 1;
            (
                self.interactions[i].response.clone(),
                MatchKind::Exact,
                Some(self.interactions[i].step),
            )
        } else if let Some(i) =
            (0..self.interactions.len()).find(|&i| self.interactions[i].key == key)
        {
            // identical request repeated beyond the recording
            self.stats.repeated += 1;
            self.stats.drifts.push(format!(
                "extra call: repeated {method} {path} beyond the recording"
            ));
            eprintln!("tape: replay drift -- repeated {method} {path} beyond the recording (serving recorded response again)");
            (
                self.interactions[i].response.clone(),
                MatchKind::Repeated,
                Some(self.interactions[i].step),
            )
        } else {
            self.stats.misses += 1;
            let closest = self.closest(incoming);
            match closest {
                Some(i) if !self.strict => {
                    self.stats.drifts.push(format!(
                        "no recorded exchange matches {method} {path} (served closest: step {})",
                        self.interactions[i].step
                    ));
                    eprintln!(
                        "tape: replay drift -- no recorded exchange matches {method} {path} (serving closest recorded: step {})",
                        self.interactions[i].step
                    );
                    (
                        self.interactions[i].response.clone(),
                        MatchKind::MissClosest,
                        Some(self.interactions[i].step),
                    )
                }
                _ => {
                    let detail = match closest {
                        Some(i) => format!(
                            "no recorded exchange matches {method} {path} (closest was step {})",
                            self.interactions[i].step
                        ),
                        None => format!("no recorded exchange matches {method} {path}"),
                    };
                    self.stats.drifts.push(detail.clone());
                    eprintln!("tape: replay drift -- {detail}");
                    (
                        synthetic_error(502, "tape_replay_drift", &detail),
                        MatchKind::MissNoMatch,
                        None,
                    )
                }
            }
        };

        if let Some(cb) = &self.observed {
            let mut ev = llm::event_from_exchange(0.0, 0.0, incoming, &response, 0.0);
            ev.ts_unix_ms = Some(unix_ms_now());
            let mut meta = Map::new();
            meta.insert("observed".into(), json!(true));
            meta.insert("match".into(), json!(kind.as_str()));
            if let Some(step) = matched_step {
                meta.insert("matched_step".into(), json!(step));
            }
            ev.meta = Some(Value::Object(meta));
            cb(ev);
        }

        (response, kind, matched_step)
    }

    pub fn finish_stats(&mut self) -> ReplayStats {
        self.stats.unconsumed = self.consumed.iter().filter(|c| !**c).count();
        self.stats.clone()
    }
}

fn synthetic_error(status: u16, kind: &str, message: &str) -> HttpResponse {
    let body = json!({"error": {"type": kind, "message": message}});
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    HttpResponse {
        status,
        headers,
        body: Some(body),
        body_encoding: "json".to_string(),
    }
}

/// Body similarity score used to pick the "closest" recorded exchange on a miss.
fn similarity(a: &HttpRequest, b: &HttpRequest) -> f64 {
    let mut score = 0.0;
    if a.method.eq_ignore_ascii_case(&b.method) {
        score += 1.0;
    } else {
        return 0.0;
    }
    if llm::normalize_path(&a.path) == llm::normalize_path(&b.path) {
        score += 3.0;
    } else {
        return 0.0;
    }
    if a.query == b.query {
        score += 0.5;
    }
    match (&a.body, &b.body) {
        (Some(Value::Object(ma)), Some(Value::Object(mb))) => {
            let keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
            let mut seen = std::collections::BTreeSet::new();
            let mut equal = 0usize;
            let mut total = 0usize;
            for k in keys {
                if !seen.insert(k) {
                    continue;
                }
                total += 1;
                if ma.get(k).is_some() && ma.get(k) == mb.get(k) {
                    equal += 1;
                }
            }
            if total > 0 {
                score += 2.0 * (equal as f64 / total as f64);
            }
        }
        (Some(Value::String(sa)), Some(Value::String(sb))) => {
            if sa == sb {
                score += 2.0;
            } else {
                let max = sa.chars().count().max(sb.chars().count()).max(1) as f64;
                let common = sa
                    .chars()
                    .zip(sb.chars())
                    .take_while(|(x, y)| x == y)
                    .count() as f64;
                score += common / max;
            }
        }
        (None, None) => score += 1.0,
        _ => {}
    }
    score
}

/// A running HTTP replay server.
pub struct ReplayServer {
    pub addr: String,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ReplayState>>,
    handle: Option<JoinHandle<()>>,
}

impl ReplayServer {
    pub fn start(addr: &str, state: ReplayState) -> Result<ReplayServer, String> {
        let server =
            tiny_http::Server::http(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
        let actual = server
            .server_addr()
            .to_ip()
            .map(|a| a.to_string())
            .unwrap_or_else(|| addr.to_string());
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(state));
        let stop_thread = stop.clone();
        let state_thread = state.clone();

        let handle = thread::spawn(move || {
            let mut handlers: Vec<JoinHandle<()>> = Vec::new();
            loop {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(request)) => {
                        let state = state_thread.clone();
                        handlers.push(thread::spawn(move || handle_replay_request(request, state)));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        // Per-connection error reported by tiny_http's accept thread —
                        // not fatal for the server (see run_rec_http).
                        eprintln!("tape: replay server connection error: {e}");
                    }
                }
                handlers.retain(|h| !h.is_finished());
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        Ok(ReplayServer {
            addr: actual,
            stop,
            state,
            handle: Some(handle),
        })
    }

    pub fn stats(&self) -> ReplayStats {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stats
            .clone()
    }

    /// Stop accepting, wait for in-flight requests, return final stats.
    pub fn stop(mut self) -> ReplayStats {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.finish_stats()
    }
}

fn handle_replay_request(mut request: tiny_http::Request, state: Arc<Mutex<ReplayState>>) {
    let started = Instant::now();
    let method = request.method().as_str().to_string();
    let url = request.url().to_string();
    let pairs = header_pairs(&request);
    let raw_body = read_body(&mut request);
    let incoming = capture_request(&method, &url, &pairs, &raw_body);
    let label = format!("{method} {}", incoming.path);

    let (mut response, kind) = {
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        let (resp, kind, _step) = st.resolve(&incoming);
        (resp, kind)
    };
    let wall = started.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "tape: replay {label} -> {} ({}, {:.0}ms)",
        response.status,
        kind.as_str(),
        wall
    );
    // content-type sanity: keep recorded headers; strip hop-by-hop in respond()
    let headers = std::mem::take(&mut response.headers);
    let body = llm::decode_body(&response.body, &response.body_encoding);
    respond(request, response.status, &headers, body);
}

/// Group interaction counts by layer for the "replaying ..." banner.
pub fn interaction_breakdown(interactions: &[ReplayInteraction]) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for it in interactions {
        *out.entry(it.layer.clone()).or_default() += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Event, HttpRequest, HttpResponse};

    fn req(method: &str, path: &str, body: Value) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            path: path.into(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: Some(body),
            body_encoding: "json".into(),
        }
    }

    fn resp(status: u16, body: Value) -> HttpResponse {
        HttpResponse {
            status,
            headers: BTreeMap::new(),
            body: Some(body),
            body_encoding: "json".into(),
        }
    }

    fn inter(step: usize, request: HttpRequest, response: HttpResponse) -> ReplayInteraction {
        let key = request_key(&request);
        ReplayInteraction {
            step,
            layer: "llm".into(),
            request,
            response,
            key,
        }
    }

    #[test]
    fn parse_url_splits_path_and_canonical_query() {
        let (path, query, raw) = parse_url("/v1/messages?beta=true&x=1");
        assert_eq!(path, "/v1/messages");
        assert_eq!(query.get("beta").unwrap(), "true");
        assert_eq!(query.get("x").unwrap(), "1");
        assert_eq!(raw.as_deref(), Some("beta=true&x=1"));
        assert_eq!(canonical_query(&query), "beta=true&x=1");

        let (_, q2, _) = parse_url("/p?a=1&a=2");
        assert_eq!(q2.get("a").unwrap(), "1,2");
    }

    #[test]
    fn volatile_and_secret_headers_are_never_stored() {
        let pairs: Vec<(String, String)> = [
            ("Authorization", "Bearer secret"),
            ("x-api-key", "sk-ant-secret"),
            ("Cookie", "sid=1"),
            ("Content-Type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("Host", "api.anthropic.com"),
            ("User-Agent", "sdk"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = filter_request_headers(&pairs);
        assert!(out.contains_key("content-type"));
        assert!(out.contains_key("anthropic-version"));
        for banned in ["authorization", "x-api-key", "cookie", "host", "user-agent"] {
            assert!(!out.contains_key(banned), "{banned} must not be stored");
        }
    }

    #[test]
    fn request_key_ignores_json_key_order_and_trailing_slash() {
        let a = HttpRequest {
            method: "post".into(),
            path: "/v1/messages".into(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: Some(json!({"a": 1, "b": 2})),
            body_encoding: "json".into(),
        };
        let b = HttpRequest {
            method: "POST".into(),
            path: "/v1/messages/".into(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: Some(json!({"b": 2, "a": 1})),
            body_encoding: "json".into(),
        };
        assert_eq!(request_key(&a), request_key(&b));
    }

    #[test]
    fn replay_state_exact_then_repeated_then_closest() {
        let r1 = req(
            "POST",
            "/v1/messages",
            json!({"model": "m", "messages": [{"role": "user", "content": "a"}]}),
        );
        let mut st = ReplayState::new(
            vec![inter(5, r1.clone(), resp(200, json!({"ok": true})))],
            false,
            None,
        );

        let (r, k, step) = st.resolve(&r1);
        assert_eq!(k, MatchKind::Exact);
        assert_eq!(r.status, 200);
        assert_eq!(step, Some(5));

        let (_, k, _) = st.resolve(&r1);
        assert_eq!(k, MatchKind::Repeated);

        let other = req(
            "POST",
            "/v1/messages",
            json!({"model": "m", "messages": [{"role": "user", "content": "b"}]}),
        );
        let (r, k, _) = st.resolve(&other);
        assert_eq!(k, MatchKind::MissClosest);
        assert_eq!(r.status, 200);

        let stats = st.finish_stats();
        assert_eq!(stats.served, 1);
        assert_eq!(stats.repeated, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.unconsumed, 0);
        assert_eq!(stats.exit_code(), 1);
    }

    #[test]
    fn replay_state_strict_miss_returns_502_and_counts_unconsumed() {
        let r1 = req(
            "POST",
            "/v1/messages",
            json!({"model": "m", "messages": [{"role": "user", "content": "a"}]}),
        );
        let mut st = ReplayState::new(
            vec![inter(5, r1.clone(), resp(200, json!({"ok": true})))],
            true,
            None,
        );
        let other = req(
            "POST",
            "/v1/messages",
            json!({"model": "m", "messages": [{"role": "user", "content": "b"}]}),
        );
        let (r, k, step) = st.resolve(&other);
        assert_eq!(k, MatchKind::MissNoMatch);
        assert_eq!(r.status, 502);
        assert_eq!(step, None);
        let stats = st.finish_stats();
        assert_eq!(stats.unconsumed, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn clean_replay_exit_code_zero() {
        let r1 = req(
            "POST",
            "/v1/messages",
            json!({"model": "m", "messages": []}),
        );
        let mut st = ReplayState::new(
            vec![inter(0, r1.clone(), resp(200, json!({"ok": true})))],
            false,
            None,
        );
        let (_, k, _) = st.resolve(&r1);
        assert_eq!(k, MatchKind::Exact);
        let stats = st.finish_stats();
        assert_eq!(stats.exit_code(), 0);
    }

    #[test]
    fn replay_emits_observed_event_with_normalized_llm_output() {
        let sink: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
        let s2 = sink.clone();
        let cb: ObservedCallback =
            Arc::new(move |ev| s2.lock().unwrap_or_else(|p| p.into_inner()).push(ev));
        let r1 = req(
            "POST",
            "/v1/messages",
            json!({"model": "claude-x", "messages": []}),
        );
        let resp1 = HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: Some(Value::String(
                "{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"stop_reason\":\"end_turn\"}"
                    .into(),
            )),
            body_encoding: "text".into(),
        };
        let mut st = ReplayState::new(vec![inter(3, r1.clone(), resp1)], false, Some(cb));
        st.resolve(&r1);
        let got = sink.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].layer, "llm");
        assert_eq!(got[0].input.as_ref().unwrap()["model"], "claude-x");
        assert_eq!(got[0].output.as_ref().unwrap()["text"], "hi");
        assert!(got[0].ts_unix_ms.is_some());
    }
}
