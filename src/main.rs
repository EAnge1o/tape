//! tape — unified tape recorder & offline replay for LLM / MCP / HTTP agent runs.
//!
//! One binary, three layers, one timeline:
//!
//! ```text
//! tape rec  --name run1 -- python my_mcp_server.py        # MCP stdio proxy ⏺
//! tape rec  --name run1 --listen 127.0.0.1:8787 \
//!           --upstream https://api.anthropic.com        # HTTP / LLM proxy ⏺
//! tape rec  --name run1 --listen 127.0.0.1:8787 \
//!           --upstream https://api.anthropic.com \
//!           -- python my_mcp_server.py                  # both, one trace ⏺
//! tape play run1                                          # MCP stdio replay ▶
//! tape play run1 --listen 127.0.0.1:8787                  # HTTP / LLM replay ▶
//! tape diff run1 run2                                     # exit 0 / 1 / 2 ⏩
//! tape ci   run1 -- python agent.py                       # replay + GitHub annotations
//! ```
//!
//! Legacy tapedeck / mcptape runs and mocktape YAML cassettes are resolved and
//! read transparently.

mod annotate;
mod ci;
mod diff;
mod http;
mod llm;
mod mcp;
mod model;
mod store;
mod upstream;

use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static CTRLC: AtomicBool = AtomicBool::new(false);

/// Ctrl+C sets a flag instead of killing the process, so traces are flushed
/// and `meta.json` is written. Implemented with direct FFI to avoid the
/// `windows-sys` / `libc` crates.
#[cfg(windows)]
fn install_ctrlc() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
        CTRLC.store(true, Ordering::SeqCst);
        1
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    });
}

#[cfg(unix)]
fn install_ctrlc() {
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    extern "C" fn handler(_sig: i32) {
        CTRLC.store(true, Ordering::SeqCst);
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        signal(2 /* SIGINT */, handler);
    });
}

fn ctrlc_pressed() -> bool {
    CTRLC.load(Ordering::SeqCst)
}

/// Ctrl+C in a mode whose main thread is blocked on stdio: finish the tape
/// (flush meta.json) and exit 130.
fn spawn_ctrlc_watcher(rec: Option<Arc<store::Recorder>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(50));
        if ctrlc_pressed() {
            if let Some(r) = &rec {
                let dir = r.finish();
                eprintln!("[interrupted: tape saved -> {}]", dir.display());
            }
            std::process::exit(130);
        }
    });
}

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "tape",
    version,
    about = "📼 Unified tape recorder & offline replay for LLM / MCP / HTTP agent runs: rec ⏺ · play ▶ · diff ⏩ · ci",
    long_about = None
)]
struct Cli {
    /// Run storage root (default: .tape/runs)
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record: MCP stdio proxy and/or HTTP reverse proxy into one unified trace
    Rec(RecArgs),
    /// Replay a recorded run offline: MCP stdio server and/or HTTP replay server
    Play(PlayArgs),
    /// Diff two runs (exit 0 identical, 1 content drift, 2 structural drift)
    Diff(DiffArgs),
    /// Replay a baseline in CI and emit GitHub annotations for every drift
    Ci(CiArgs),
    /// List recorded runs (unified + legacy tapedeck / mcptape / mocktape)
    Ls(LsArgs),
    /// Show the cross-layer timeline (LLM + MCP + HTTP aligned by time)
    Report(ReportArgs),
}

#[derive(Args)]
struct RecArgs {
    /// Run name (default: session)
    #[arg(long, default_value = "session")]
    name: String,
    /// Address for the HTTP recording proxy, e.g. 127.0.0.1:8787
    #[arg(long)]
    listen: Option<String>,
    /// Upstream base URL the HTTP proxy forwards to, e.g. https://api.anthropic.com
    #[arg(long)]
    upstream: Option<String>,
    /// Stop an HTTP-only recorder after N recorded requests (scripting / tests)
    #[arg(long)]
    max_requests: Option<usize>,
    /// MCP server command to wrap over stdio (put it after --; -- is optional)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct PlayArgs {
    /// Run name, directory, or mocktape .yaml cassette
    run: String,
    /// Also serve MCP over stdio (default when --listen is not given)
    #[arg(long)]
    stdio: bool,
    /// Run an HTTP replay server on this address, e.g. 127.0.0.1:8787 (or :0)
    #[arg(long)]
    listen: Option<String>,
    /// MCP replay: on drift serve the next recorded exchange instead of an error
    #[arg(long)]
    lenient: bool,
    /// HTTP replay: on miss return 502 instead of the closest recorded response
    #[arg(long)]
    strict: bool,
    /// Stop the HTTP replay server after N requests (scripting / tests)
    #[arg(long)]
    max_requests: Option<usize>,
}

#[derive(Args)]
struct DiffArgs {
    /// Baseline run (name or path)
    a: String,
    /// Run to compare against the baseline (name or path)
    b: String,
    /// Context steps shown before each drift
    #[arg(long, default_value_t = 2)]
    context: usize,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct CiArgs {
    /// Baseline run (name or path): the recorded tape to replay / compare against
    baseline: String,
    /// Optional second recorded run to compare against the baseline
    new: Option<String>,
    /// Run this agent command under offline replay, capture what it does, and diff
    #[arg(last = true)]
    command: Vec<String>,
    /// Print machine-readable JSON instead of the text report
    #[arg(long)]
    json: bool,
    /// Emit GitHub workflow-command annotations (default: auto when GITHUB_ACTIONS=true)
    #[arg(long)]
    github: bool,
    /// Don't save the observed trace under .tape/runs
    #[arg(long)]
    no_save: bool,
    /// Context steps shown before each drift
    #[arg(long, default_value_t = 2)]
    context: usize,
}

#[derive(Args)]
struct LsArgs {
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct ReportArgs {
    /// Run name or path
    run: String,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

fn main() {
    let cli = Cli::parse();
    let roots = store::Roots::new(cli.root.clone());
    let code = match cli.cmd {
        Cmd::Rec(a) => cmd_rec(&roots, a),
        Cmd::Play(a) => cmd_play(&roots, a),
        Cmd::Diff(a) => cmd_diff(&roots, a),
        Cmd::Ci(a) => cmd_ci(&roots, a),
        Cmd::Ls(a) => cmd_ls(&roots, a),
        Cmd::Report(a) => cmd_report(&roots, a),
    };
    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// rec
// ---------------------------------------------------------------------------

fn cmd_rec(roots: &store::Roots, args: RecArgs) -> i32 {
    if args.command.is_empty() && args.listen.is_none() {
        eprintln!(
            "error: nothing to record — give an MCP server command after `--` and/or --listen ADDR --upstream URL"
        );
        return 2;
    }
    if args.listen.is_some() && args.upstream.is_none() {
        eprintln!("error: --listen requires --upstream URL");
        return 2;
    }
    let server_command = if args.command.is_empty() {
        None
    } else {
        Some(args.command.clone())
    };
    let rec =
        match store::Recorder::create(roots, &args.name, args.upstream.clone(), server_command) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                eprintln!("error: {e}");
                return 2;
            }
        };
    install_ctrlc();
    let stop = Arc::new(AtomicBool::new(false));

    let http_thread = if let (Some(addr), Some(upstream)) = (&args.listen, &args.upstream) {
        let rec2 = rec.clone();
        let stop2 = stop.clone();
        let addr = addr.clone();
        let upstream = upstream.clone();
        Some(std::thread::spawn(move || {
            http::run_rec_http(&addr, &upstream, rec2, stop2)
        }))
    } else {
        None
    };

    let code;
    if !args.command.is_empty() {
        spawn_ctrlc_watcher(Some(rec.clone()));
        code = match mcp::run_mcp_rec(rec.clone(), args.command.clone()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        };
        stop.store(true, Ordering::SeqCst);
        if let Some(h) = http_thread {
            if let Err(e) = h.join() {
                eprintln!("tape: HTTP proxy thread panicked: {e:?}");
            }
        }
    } else {
        // HTTP-only: record until Ctrl+C (or --max-requests)
        while !ctrlc_pressed() {
            if let Some(max) = args.max_requests {
                if rec.event_count() >= max {
                    // let the last handler finish relaying its response
                    std::thread::sleep(Duration::from_millis(120));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        stop.store(true, Ordering::SeqCst);
        if let Some(h) = http_thread {
            let _ = h.join();
        }
        code = 0;
    }

    let run_dir = rec.finish();
    let counts = rec.layer_counts();
    let breakdown: Vec<String> = counts.iter().map(|(l, n)| format!("{l}={n}")).collect();
    let breakdown = if breakdown.is_empty() {
        "empty".to_string()
    } else {
        breakdown.join(" ")
    };
    eprintln!(
        "[recorded {} events -> {} | {}]",
        rec.event_count(),
        run_dir.display(),
        breakdown
    );
    code
}

// ---------------------------------------------------------------------------
// play
// ---------------------------------------------------------------------------

fn mcp_observe_file() -> Option<PathBuf> {
    std::env::var("TAPE_OBSERVE_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
}

fn print_replay_stats(label: &str, st: &http::ReplayStats) {
    eprintln!(
        "[replayed {:?}: served {} exchange(s) ({} exact, {} repeated), {} miss(es), {} recorded exchange(s) never requested, 0 live calls]",
        label, st.served, st.served, st.repeated, st.misses, st.unconsumed
    );
}

fn cmd_play(roots: &store::Roots, args: PlayArgs) -> i32 {
    let run = match store::load_ref(roots, &args.run) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    install_ctrlc();

    let http_mode = args.listen.is_some();
    let do_mcp = args.stdio || !http_mode;
    let mcp_opts = mcp::McpReplayOptions {
        lenient: args.lenient,
        label: run.name.clone(),
        observe_file: mcp_observe_file(),
    };

    if !http_mode {
        if !run.has_layer("mcp") {
            eprintln!(
                "error: run '{}' has no MCP events (layers: {}). Use `tape play {} --listen ADDR` to replay its HTTP/LLM exchanges.",
                run.name,
                run.breakdown(),
                args.run
            );
            return 2;
        }
        return mcp::run_mcp_play(&run.events, &mcp_opts);
    }

    let interactions = http::interactions_from_run(&run);
    if interactions.is_empty() {
        eprintln!(
            "error: run '{}' has no HTTP/LLM exchanges to replay over HTTP (layers: {})",
            run.name,
            run.breakdown()
        );
        return 2;
    }
    let observed = store::env_observed_callback();
    let state = http::ReplayState::new(interactions.clone(), args.strict, observed);
    let listen = args.listen.clone().unwrap_or_default();
    let server = match http::ReplayServer::start(&listen, state) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let mut bd: Vec<String> = http::interaction_breakdown(&interactions)
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    bd.sort();
    eprintln!(
        "tape: replaying '{}' on http://{} ({} interaction(s): {})",
        run.name,
        server.addr,
        interactions.len(),
        bd.join(", ")
    );
    if args.strict {
        eprintln!("tape: strict mode — unmatched requests get a 502 tape_replay_drift");
    }

    if do_mcp {
        // HTTP replay runs in the background; MCP stdio replay on the main thread.
        if !run.has_layer("mcp") {
            eprintln!("tape: note: run has no MCP events; --stdio has nothing to serve");
        }
        let code = mcp::run_mcp_play(&run.events, &mcp_opts);
        let st = server.stop();
        print_replay_stats(&run.name, &st);
        return if code != 0 { code } else { st.exit_code() };
    }

    // HTTP-only: wait for Ctrl+C (or --max-requests)
    loop {
        if ctrlc_pressed() {
            break;
        }
        if let Some(max) = args.max_requests {
            if server.stats().requests >= max {
                // give in-flight handlers a moment to record their results
                std::thread::sleep(Duration::from_millis(60));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let st = server.stop();
    print_replay_stats(&run.name, &st);
    st.exit_code()
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

fn cmd_diff(roots: &store::Roots, args: DiffArgs) -> i32 {
    let a = match store::load_ref(roots, &args.a) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let b = match store::load_ref(roots, &args.b) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let report = diff::diff_runs(&a, &b, args.context);
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).unwrap_or_default()
        );
    } else {
        println!("{}", report.render());
    }
    report.exit_code()
}

// ---------------------------------------------------------------------------
// ci
// ---------------------------------------------------------------------------

fn cmd_ci(roots: &store::Roots, args: CiArgs) -> i32 {
    let github = args.github || annotate::in_github_actions();
    let opts = ci::CiOptions {
        new: args.new,
        command: args.command,
        json: args.json,
        github,
        save_observed: !args.no_save,
        context: args.context,
    };
    ci::run_ci(roots, &args.baseline, &opts)
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

fn cmd_ls(roots: &store::Roots, args: LsArgs) -> i32 {
    let entries = store::list_entries(roots);
    if entries.is_empty() {
        println!(
            "no runs under {} (also searched legacy .tapedeck/runs, .mcptape/runs, cassettes/)",
            roots.unified.display()
        );
        return 0;
    }
    if args.json {
        let mut arr = Vec::new();
        for e in &entries {
            match store::load_run_path(&e.path) {
                Ok(run) => arr.push(json!({
                    "path": e.path.display().to_string(),
                    "format": e.format.label(),
                    "name": run.name,
                    "steps": run.steps(),
                    "layers": run.layers(),
                    "breakdown": run.breakdown(),
                })),
                Err(err) => arr.push(json!({
                    "path": e.path.display().to_string(),
                    "format": e.format.label(),
                    "error": err,
                })),
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Array(arr)).unwrap_or_default()
        );
        return 0;
    }

    let width = entries
        .iter()
        .map(|e| e.path.display().to_string().chars().count())
        .max()
        .unwrap_or(10)
        .max(12)
        + 2;
    println!(
        "{:<width$} {:<9} {:>5}  {:<14} name",
        "run", "format", "steps", "layers"
    );
    for e in &entries {
        let path = e.path.display().to_string();
        match store::load_run_path(&e.path) {
            Ok(run) => println!(
                "{:<width$} {:<9} {:>5}  {:<14} {}",
                path,
                e.format.label(),
                run.steps(),
                run.layers().join(","),
                run.name
            ),
            Err(err) => println!(
                "{:<width$} {:<9}  unreadable: {err}",
                path,
                e.format.label()
            ),
        }
    }
    0
}

// ---------------------------------------------------------------------------
// report (cross-layer timeline)
// ---------------------------------------------------------------------------

fn cmd_report(roots: &store::Roots, args: ReportArgs) -> i32 {
    let run = match store::load_ref(roots, &args.run) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if args.json {
        let events: Vec<Value> = run
            .events
            .iter()
            .map(|e| {
                json!({
                    "i": e.i,
                    "ts_ms": e.ts_ms,
                    "wall_ms": e.wall_ms,
                    "layer": e.layer_str(),
                    "kind": e.kind,
                    "label": e.label(),
                    "summary": e.summary(),
                })
            })
            .collect();
        let out = json!({
            "name": run.name,
            "source": run.source.label(),
            "steps": run.steps(),
            "layers": run.layers(),
            "breakdown": run.breakdown(),
            "meta": run.meta,
            "events": events,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }

    println!(
        "run {}  (name: {}, {} steps: {}, source: {})",
        run.dir
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| run.name.clone()),
        run.name,
        run.steps(),
        run.breakdown(),
        run.source.label()
    );
    if let Some(ra) = run.meta.get("recorded_at").and_then(|v| v.as_str()) {
        println!("  recorded_at: {ra}");
    }
    if let Some(up) = run.meta.get("upstream").and_then(|v| v.as_str()) {
        println!("  upstream: {up}");
    }
    if let Some(cmd) = run.meta.get("server_command").and_then(|v| v.as_array()) {
        let joined: Vec<String> = cmd
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_string())
            .collect();
        println!("  server: {}", joined.join(" "));
    }
    if let Some(pv) = run.meta.get("protocol_version").and_then(|v| v.as_str()) {
        println!("  protocol: {pv}");
    }
    println!();
    let iw = run
        .events
        .iter()
        .map(|e| e.i.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2);
    println!("  {:>iw$}  {:>10}  {:<5}  what", "#", "time", "layer");
    for e in &run.events {
        let wall = if e.wall_ms > 0.0 {
            format!(" ({:.1}ms)", e.wall_ms)
        } else {
            String::new()
        };
        println!(
            "  {:>iw$}  {:>9.1}ms  {:<5}  {}{}",
            e.i,
            e.ts_ms,
            e.layer_str(),
            e.summary(),
            wall
        );
    }
    0
}
