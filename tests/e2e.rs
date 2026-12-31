//! Black-box end-to-end tests: drive the built `tape` binary the way a user
//! would, in throwaway directories.
//!
//! Python is only needed for the example fixtures (mock LLM upstream, demo
//! MCP server / agent). Tests that need it skip themselves when no `python`
//! / `python3` / `py` is on PATH.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn tape() -> String {
    env!("CARGO_BIN_EXE_tape").to_string()
}

fn examples_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples")
}

fn python() -> Option<String> {
    for cand in ["python", "python3", "py"] {
        let ok = Command::new(cand)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(cand.to_string());
        }
    }
    None
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = env::temp_dir().join(format!("tape-e2e-{tag}-{}-{n}-{nanos}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// Tests that bind ports run one at a time inside this test binary, so a port
/// handed out by `free_port()` can never be grabbed by a sibling test.
static PORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn port_lock() -> std::sync::MutexGuard<'static, ()> {
    PORT_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn wait_for_port(port: u16, secs: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        if TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            return true;
        }
        thread::sleep(Duration::from_millis(40));
    }
    false
}

fn wait_child(child: &mut Child, secs: u64) -> Option<i32> {
    let start = Instant::now();
    loop {
        match child.try_wait().unwrap() {
            Some(status) => return status.code(),
            None => {
                if start.elapsed() > Duration::from_secs(secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Run a command to completion with a timeout; returns (exit code, stdout, stderr).
fn run(cmd: &mut Command, secs: u64) -> (Option<i32>, String, String) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn command");
    let code = wait_child(&mut child, secs);
    let out = child.wait_with_output().expect("collect output");
    (
        code,
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn find_run_dir(root: &Path, name: &str) -> PathBuf {
    let runs = root.join(".tape").join("runs");
    let suffix = format!("-{name}");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(&runs).unwrap().flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.ends_with(&suffix)
            && !fname.contains("-ci-")
            && entry.path().join("trace.jsonl").exists()
        {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, entry.path()));
            }
        }
    }
    best.map(|(_, p)| p)
        .unwrap_or_else(|| panic!("no run named {name} under {}", runs.display()))
}

/// Minimal HTTP/1.1 request over a raw socket; returns the raw response text.
fn http_request(port: u16, method: &str, path: &str, content_type: &str, body: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// An interactive stdio child (used to drive `tape play` as an MCP server).
struct StdioProc {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl StdioProc {
    fn spawn(cmd: &mut Command) -> StdioProc {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn stdio process");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        StdioProc {
            child,
            stdin,
            lines: rx,
        }
    }

    fn send(&mut self, v: serde_json::Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv_json(&self) -> serde_json::Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("timed out waiting for a JSON-RPC line");
        serde_json::from_str(&line).expect("valid JSON-RPC line")
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

// ---------------------------------------------------------------------------
// A. MCP: rec -> play -> drift -> diff
// ---------------------------------------------------------------------------

#[test]
fn mcp_rec_play_diff_roundtrip() {
    let Some(py) = python() else {
        eprintln!("skipping: python not found");
        return;
    };
    let tmp = TempDir::new("mcp");
    let client = examples_dir().join("demo_mcp_client.py");
    let server = examples_dir().join("demo_mcp_server.py");
    let t = tape();

    // record the stable session through the transparent stdio proxy
    let (code, out, err) = run(
        Command::new(&py)
            .current_dir(tmp.path())
            .arg(&client)
            .arg("--")
            .arg(&t)
            .arg("rec")
            .arg("--name")
            .arg("stable")
            .arg("--")
            .arg(&py)
            .arg(&server),
        60,
    );
    assert_eq!(code, Some(0), "rec failed: {err}\n{out}");
    assert!(out.contains("tools: echo, add"), "stdout: {out}");
    assert!(out.contains("add(2, 3): 5"), "stdout: {out}");

    // replay offline: same answers, no server process
    let (code, out, err) = run(
        Command::new(&py)
            .current_dir(tmp.path())
            .arg(&client)
            .arg("--")
            .arg(&t)
            .arg("play")
            .arg("stable"),
        60,
    );
    assert_eq!(code, Some(0), "play failed: {err}\n{out}");
    assert!(out.contains("server: demo-tools"), "stdout: {out}");
    assert!(out.contains("add(2, 3): 5"), "stdout: {out}");

    // the tool changes (2+3 -> 6); record again and diff
    let (code, out, _) = run(
        Command::new(&py)
            .current_dir(tmp.path())
            .env("MCP_DEMO_DRIFT", "1")
            .arg(&client)
            .arg("--")
            .arg(&t)
            .arg("rec")
            .arg("--name")
            .arg("drift")
            .arg("--")
            .arg(&py)
            .arg(&server),
        60,
    );
    assert_eq!(code, Some(0), "drift rec: {out}");
    assert!(out.contains("add(2, 3): 6"), "stdout: {out}");

    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .args(["diff", "stable", "drift"]),
        30,
    );
    assert_eq!(code, Some(1), "diff exit code; output:\n{out}");
    assert!(out.contains("tool 结果变了"), "diff output:\n{out}");
    let summary = out
        .lines()
        .find(|l| l.starts_with("summary:"))
        .unwrap_or("");
    assert!(summary.contains("tool 结果变了"), "summary line: {summary}");

    // diffing a run against itself is clean (exit 0)
    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .args(["diff", "stable", "stable"]),
        30,
    );
    assert_eq!(code, Some(0), "self diff:\n{out}");
    assert!(out.contains("runs are identical"));

    // ls lists both runs as unified-format MCP tapes
    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .args(["ls", "--json"]),
        30,
    );
    assert_eq!(code, Some(0));
    let listing: serde_json::Value = serde_json::from_str(&out).expect("ls --json");
    let arr = listing.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // 9 events: init req/resp, initialized notification, tools/list req/resp, echo req/resp, add req/resp
    assert!(arr
        .iter()
        .all(|e| e["format"] == "tape" && e["breakdown"] == "mcp=9" && e["layers"][0] == "mcp"));
}

// ---------------------------------------------------------------------------
// B. Combined LLM + MCP: rec -> report -> ci replay -> drift annotations
// ---------------------------------------------------------------------------

#[test]
fn combined_layers_replay_and_ci_annotations() {
    let Some(py) = python() else {
        eprintln!("skipping: python not found");
        return;
    };
    let _ports = port_lock();
    let tmp = TempDir::new("combined");
    let mock_port = free_port();
    let proxy_port = free_port();
    let agent = examples_dir().join("demo_agent.py");
    let mcp_server = examples_dir().join("demo_mcp_server.py");
    let mock = examples_dir().join("mock_llm_server.py");
    let t = tape();

    // mock upstream, exits by itself after serving the agent's two LLM calls
    let mut mock_child = Command::new(&py)
        .arg(&mock)
        .arg(mock_port.to_string())
        .arg("2")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mock upstream");
    assert!(wait_for_port(mock_port, 30), "mock upstream did not start");

    // live run: `tape rec` wraps the MCP server over stdio AND runs the HTTP
    // recording proxy on the same trace
    let rec_cmd = format!(
        "\"{t}\" rec --name demo --listen 127.0.0.1:{proxy_port} --upstream http://127.0.0.1:{mock_port} -- \"{py}\" \"{}\"",
        mcp_server.display()
    );
    let (code, out, err) = run(
        Command::new(&py)
            .current_dir(tmp.path())
            .arg(&agent)
            .env("MCP_SERVER_CMD", &rec_cmd)
            .env("LLM_BASE_URL", format!("http://127.0.0.1:{proxy_port}")),
        90,
    );
    let _ = mock_child.wait();
    assert_eq!(code, Some(0), "live agent failed: {err}\n{out}");
    assert!(
        out.contains("final answer: The answer is 5."),
        "stdout: {out}"
    );

    // one cross-layer timeline: both LLM and MCP events, in order
    let (code, rep, _) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .args(["report", "demo"]),
        30,
    );
    assert_eq!(code, Some(0));
    assert!(
        rep.contains("llm=2") && rep.contains("mcp=7"),
        "report:\n{rep}"
    );
    let llm_at = rep
        .lines()
        .position(|l| l.contains(" llm "))
        .expect("llm line");
    let mcp_at = rep
        .lines()
        .position(|l| l.contains(" mcp "))
        .expect("mcp line");
    assert!(
        mcp_at < llm_at,
        "expected MCP init before the first LLM call:\n{rep}"
    );

    // secrets are never written to the tape
    let trace = fs::read_to_string(find_run_dir(tmp.path(), "demo").join("trace.jsonl")).unwrap();
    assert!(!trace.contains("sk-ant-demo"), "api key leaked into trace");
    assert!(!trace.contains("should-never-be-recorded"));

    // ci replay of the unchanged agent: identical, exit 0
    let (code, out, err) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .args(["ci", "demo", "--"])
            .arg(&py)
            .arg(&agent),
        90,
    );
    assert_eq!(code, Some(0), "ci clean run failed: {err}\n{out}");
    assert!(out.contains("runs are identical"), "ci output:\n{out}");

    // ci replay of a drifted agent (tool called with different args):
    // GitHub annotations + job summary, exit 1
    let summary_path = tmp.path().join("step-summary.md");
    let (code, out, err) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .env("AGENT_TOOL_ARGS", "2,4")
            .env("GITHUB_STEP_SUMMARY", &summary_path)
            .args(["ci", "demo", "--github", "--"])
            .arg(&py)
            .arg(&agent),
        90,
    );
    assert_eq!(
        code,
        Some(1),
        "ci drift exit code; stderr: {err}\nstdout: {out}"
    );
    assert!(out.contains("tool call 参数变了"), "ci output:\n{out}");
    assert!(out.contains("最终答案漂移"), "ci output:\n{out}");
    assert!(
        out.lines().any(
            |l| l.starts_with("::error title=tape · 第 ") && l.contains("tool call 参数变了::")
        ),
        "missing GitHub annotation line:\n{out}"
    );
    let summary = fs::read_to_string(&summary_path).expect("step summary written");
    assert!(summary.contains("tape ci"), "summary: {summary}");
    assert!(summary.contains("tool call 参数变了"), "summary: {summary}");

    // JSON output carries the machine-readable drift list
    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .env("AGENT_TOOL_ARGS", "2,4")
            .args(["ci", "demo", "--json", "--no-save", "--"])
            .arg(&py)
            .arg(&agent),
        90,
    );
    assert_eq!(code, Some(1));
    let j: serde_json::Value = serde_json::from_str(&out).expect("ci --json");
    assert_eq!(j["same"], false);
    assert_eq!(j["exit_code"], 1);
    assert!(
        j["agent_stdout"].as_str().unwrap().contains("final answer"),
        "captured agent stdout"
    );
    assert!(j["summary"]
        .as_str()
        .unwrap()
        .contains("tool call 参数变了"));
    let codes: Vec<&str> = j["drifts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"tool_call_args"), "codes: {codes:?}");
}

// ---------------------------------------------------------------------------
// C. Legacy formats: tapedeck, mcptape, mocktape — read transparently
// ---------------------------------------------------------------------------

#[test]
fn legacy_formats_are_read_transparently() {
    let _ports = port_lock();
    let tmp = TempDir::new("legacy");
    let t = tape();
    let root = tmp.path();

    // -- legacy mcptape run (.mcptape/runs/<stamp>-<name>/, schema v1) --
    let legacy_mcp = root.join(".mcptape/runs/20261220-120000-legacy-mcp");
    write_file(
        &legacy_mcp.join("meta.json"),
        r#"{"schema_version": 1, "name": "legacy-mcp"}"#,
    );
    write_file(
        &legacy_mcp.join("trace.jsonl"),
        concat!(
            r#"{"v":1,"i":0,"dir":"c2s","kind":"request","method":"initialize","id":1,"params":{"protocolVersion":"2025-06-18"},"payload":null,"for_method":null,"for_params":null,"wall_ms":0}"#,
            "\n",
            r#"{"v":1,"i":1,"dir":"s2c","kind":"response","method":null,"id":1,"params":null,"payload":{"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"legacy-srv","version":"0.1"}}},"for_method":"initialize","for_params":{"protocolVersion":"2025-06-18"},"wall_ms":1.0}"#,
            "\n",
            r#"{"v":1,"i":2,"dir":"c2s","kind":"request","method":"tools/call","id":2,"params":{"name":"add","arguments":{"a":2,"b":3}},"payload":null,"for_method":null,"for_params":null,"wall_ms":0}"#,
            "\n",
            r#"{"v":1,"i":3,"dir":"s2c","kind":"response","method":null,"id":2,"params":null,"payload":{"result":{"content":[{"type":"text","text":"5"}]}},"for_method":"tools/call","for_params":{"name":"add","arguments":{"a":2,"b":3}},"wall_ms":1.0}"#,
            "\n",
        ),
    );

    // -- legacy tapedeck runs (.tapedeck/runs/..., schema v1) --
    let tapedeck_trace = |answer: &str| {
        format!(
            concat!(
                r#"{{"v":1,"i":0,"kind":"model","name":"model.plan","input":["coffee"],"output":{{"tool":"get_price"}},"error":null,"usage":{{"prompt_tokens":10,"completion_tokens":5,"model":"deepseek-chat"}},"wall_ms":1.0}}"#,
                "\n",
                r#"{{"v":1,"i":1,"kind":"tool","name":"get_price","input":["coffee"],"output":3.5,"error":null,"usage":null,"wall_ms":0.5}}"#,
                "\n",
                r#"{{"v":1,"i":2,"kind":"model","name":"model.answer","input":["coffee"],"output":"{}","error":null,"usage":{{"prompt_tokens":10,"completion_tokens":5,"model":"deepseek-chat"}},"wall_ms":1.0}}"#,
                "\n",
            ),
            answer
        )
    };
    write_file(
        &root.join(".tapedeck/runs/20261220-120001-legacy-a/meta.json"),
        r#"{"schema": 1, "name": "legacy-a"}"#,
    );
    write_file(
        &root.join(".tapedeck/runs/20261220-120001-legacy-a/trace.jsonl"),
        &tapedeck_trace("you pay $6.30"),
    );
    write_file(
        &root.join(".tapedeck/runs/20261220-120002-legacy-b/meta.json"),
        r#"{"schema": 1, "name": "legacy-b"}"#,
    );
    write_file(
        &root.join(".tapedeck/runs/20261220-120002-legacy-b/trace.jsonl"),
        &tapedeck_trace("you pay $5.60"),
    );

    // -- legacy mocktape YAML cassette (cassettes/*.yaml) --
    write_file(
        &root.join("cassettes/api.yaml"),
        r#"# Mocktape cassette — recorded 2026-12-20T12:00:00.000Z
version: 1
recordedAt: 2026-12-20T12:00:00.000Z
upstream: https://api.example.com
interactions:
  - id: 7f3c-1
    request:
      method: GET
      path: /users
      query: { page: "1" }
      headers: { accept: application/json }
      bodyEncoding: none
    response:
      status: 200
      headers: { content-type: application/json }
      body: { users: [{ id: 1, name: Ada }] }
      bodyEncoding: json
"#,
    );

    // ls sees all three formats
    let (code, out, err) = run(Command::new(&t).current_dir(root).args(["ls"]), 30);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("tapedeck"), "ls:\n{out}");
    assert!(out.contains("mcptape"), "ls:\n{out}");
    assert!(out.contains("mocktape"), "ls:\n{out}");
    assert!(
        out.contains("legacy-a") && out.contains("legacy-mcp") && out.contains("api.yaml"),
        "ls:\n{out}"
    );

    // diff of two legacy tapedeck runs
    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(root)
            .args(["diff", "legacy-a", "legacy-b"]),
        30,
    );
    assert_eq!(code, Some(1), "diff:\n{out}");
    assert!(out.contains("最终答案漂移"), "diff:\n{out}");

    // ci annotations on legacy runs
    let (code, out, _) = run(
        Command::new(&t)
            .current_dir(root)
            .args(["ci", "legacy-a", "legacy-b", "--github"]),
        30,
    );
    assert_eq!(code, Some(1));
    assert!(
        out.lines()
            .any(|l| l.starts_with("::error title=tape · 第 2 步最终答案漂移::")),
        "annotation missing:\n{out}"
    );

    // tape play serves a legacy mcptape recording over stdio
    let mut p = StdioProc::spawn(
        Command::new(&t)
            .current_dir(root)
            .args(["play", "legacy-mcp"]),
    );
    p.send(serde_json::json!({"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}));
    let r1 = p.recv_json();
    assert_eq!(r1["id"], 10, "response echoes the incoming id: {r1}");
    assert_eq!(r1["result"]["serverInfo"]["name"], "legacy-srv");
    p.send(serde_json::json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}));
    let r2 = p.recv_json();
    assert_eq!(r2["result"]["content"][0]["text"], "5");
    drop(p.stdin);
    let code = wait_child(&mut p.child, 20);
    assert_eq!(code, Some(0), "clean MCP replay exits 0");

    // tape play --listen serves a legacy mocktape YAML cassette over HTTP
    let port = free_port();
    let mut srv = Command::new(&t)
        .current_dir(root)
        .args([
            "play",
            "cassettes/api.yaml",
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--max-requests",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn replay server");
    assert!(wait_for_port(port, 15), "replay server did not start");
    let resp = http_request(port, "GET", "/users?page=1", "application/json", "");
    assert!(resp.contains("200 OK"), "response: {resp}");
    assert!(resp.contains("Ada"), "response: {resp}");
    let code = wait_child(&mut srv, 20);
    assert_eq!(code, Some(0), "all interactions consumed -> exit 0");
}

// ---------------------------------------------------------------------------
// D. HTTP-only: rec proxy -> llm event -> replay -> strict miss
// ---------------------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn http_rec_replay_and_strict_miss() {
    let _ports = port_lock();
    let tmp = TempDir::new("http");
    let t = tape();
    let root = tmp.path();

    // in-test upstream: one Anthropic-style JSON response, then exits
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = upstream.local_addr().unwrap().port();
    let upstream_thread = thread::spawn(move || {
        if let Ok((mut s, _)) = upstream.accept() {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = s.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                    let cl = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + cl {
                        break;
                    }
                }
            }
            let body = r#"{"id":"msg_t","type":"message","role":"assistant","model":"claude-test","content":[{"type":"text","text":"hello from upstream"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":4}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });

    // record one LLM request through the reverse proxy
    let proxy_port = free_port();
    let mut rec = Command::new(&t)
        .current_dir(root)
        .args([
            "rec",
            "--name",
            "http-demo",
            "--listen",
            &format!("127.0.0.1:{proxy_port}"),
            "--upstream",
            &format!("http://127.0.0.1:{up_port}"),
            "--max-requests",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rec");
    assert!(wait_for_port(proxy_port, 15), "rec proxy did not start");

    let req_body =
        r#"{"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
    let resp = http_request(
        proxy_port,
        "POST",
        "/v1/messages",
        "application/json",
        req_body,
    );
    assert!(resp.contains("200 OK"), "proxied response: {resp}");
    assert!(
        resp.contains("hello from upstream"),
        "proxied response: {resp}"
    );
    let code = wait_child(&mut rec, 20);
    assert_eq!(code, Some(0), "rec exits cleanly after --max-requests");
    let _ = upstream_thread.join();

    // recorded as an llm-layer event with normalized output
    let (code, out, err) = run(
        Command::new(&t)
            .current_dir(root)
            .args(["report", "http-demo", "--json"]),
        30,
    );
    assert_eq!(code, Some(0), "{err}");
    let j: serde_json::Value = serde_json::from_str(&out).expect("report --json");
    assert_eq!(j["events"][0]["layer"], "llm");
    assert_eq!(j["events"][0]["kind"], "model");
    assert_eq!(j["events"][0]["label"], "claude-test");
    assert!(j["events"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("hello from upstream"));

    // replay: same request -> byte-identical recorded answer, exit 0
    let p2 = free_port();
    let mut srv = Command::new(&t)
        .current_dir(root)
        .args([
            "play",
            "http-demo",
            "--listen",
            &format!("127.0.0.1:{p2}"),
            "--max-requests",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn replay");
    assert!(wait_for_port(p2, 15), "replay server did not start");
    let resp = http_request(p2, "POST", "/v1/messages", "application/json", req_body);
    assert!(resp.contains("200 OK"), "replayed response: {resp}");
    assert!(
        resp.contains("hello from upstream"),
        "replayed response: {resp}"
    );
    assert_eq!(wait_child(&mut srv, 20), Some(0), "clean replay exits 0");

    // strict replay: changed prompt -> 502 tape_replay_drift, exit 1
    let p3 = free_port();
    let mut srv = Command::new(&t)
        .current_dir(root)
        .args([
            "play",
            "http-demo",
            "--listen",
            &format!("127.0.0.1:{p3}"),
            "--strict",
            "--max-requests",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn strict replay");
    assert!(wait_for_port(p3, 15), "strict replay server did not start");
    let changed = r#"{"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"different"}]}"#;
    let resp = http_request(p3, "POST", "/v1/messages", "application/json", changed);
    assert!(resp.contains("502"), "strict miss response: {resp}");
    assert!(
        resp.contains("tape_replay_drift"),
        "strict miss response: {resp}"
    );
    assert_eq!(
        wait_child(&mut srv, 20),
        Some(1),
        "a miss is drift -> exit 1"
    );
}

// ---------------------------------------------------------------------------
// E. SSE streaming through the recording proxy and replay
// ---------------------------------------------------------------------------

#[test]
fn anthropic_sse_is_recorded_normalized_and_replayed() {
    let Some(py) = python() else {
        eprintln!("skipping: python not found");
        return;
    };
    let _ports = port_lock();
    let tmp = TempDir::new("sse");
    let mock_port = free_port();
    let proxy_port = free_port();
    let agent = examples_dir().join("demo_agent.py");
    let mcp_server = examples_dir().join("demo_mcp_server.py");
    let mock = examples_dir().join("mock_llm_server.py");
    let t = tape();

    let mut mock_child = Command::new(&py)
        .arg(&mock)
        .arg(mock_port.to_string())
        .arg("2")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mock upstream");
    assert!(wait_for_port(mock_port, 30), "mock upstream did not start");

    let rec_cmd = format!(
        "\"{t}\" rec --name sse-demo --listen 127.0.0.1:{proxy_port} --upstream http://127.0.0.1:{mock_port} -- \"{py}\" \"{}\"",
        mcp_server.display()
    );
    let (code, out, err) = run(
        Command::new(&py)
            .current_dir(tmp.path())
            .arg(&agent)
            .env("MCP_SERVER_CMD", &rec_cmd)
            .env("LLM_BASE_URL", format!("http://127.0.0.1:{proxy_port}"))
            .env("LLM_STREAM", "1"),
        90,
    );
    let _ = mock_child.wait();
    assert_eq!(code, Some(0), "sse agent failed: {err}\n{out}");
    assert!(
        out.contains("final answer: The answer is 5."),
        "stdout: {out}"
    );

    // SSE was stored as text and normalized into {text, tool_calls, stop_reason}
    let trace =
        fs::read_to_string(find_run_dir(tmp.path(), "sse-demo").join("trace.jsonl")).unwrap();
    let first_llm = trace
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|e| e["layer"] == "llm")
        .expect("llm event");
    assert_eq!(first_llm["response"]["body_encoding"], "text");
    assert_eq!(
        first_llm["output"]["text"],
        "I'll add them with the add tool."
    );
    assert_eq!(first_llm["output"]["tool_calls"][0]["name"], "add");
    assert_eq!(first_llm["output"]["tool_calls"][0]["arguments"]["a"], 2);
    assert_eq!(first_llm["usage"]["input_tokens"], 42);

    // replay SSE offline: identical behaviour
    let (code, out, err) = run(
        Command::new(&t)
            .current_dir(tmp.path())
            .env("LLM_STREAM", "1")
            .args(["ci", "sse-demo", "--"])
            .arg(&py)
            .arg(&agent),
        90,
    );
    assert_eq!(code, Some(0), "sse ci replay failed: {err}\n{out}");
    assert!(out.contains("runs are identical"), "{out}");
}
