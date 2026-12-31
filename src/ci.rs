//! `tape ci` — offline replay in a pull request, with GitHub annotations.
//!
//! Two ways to use it:
//!
//! * `tape ci BASELINE NEW` — diff two recorded runs and annotate every drift.
//! * `tape ci BASELINE -- <agent command>` — replay BASELINE offline while
//!   running the current agent:
//!     - LLM / HTTP calls are served by an in-process replay server on an
//!       ephemeral port; the command gets `ANTHROPIC_BASE_URL` /
//!       `OPENAI_BASE_URL` / `OPENAI_API_BASE` / `TAPE_REPLAY_URL` pointing at it;
//!     - MCP servers configured as `tape play <run>` report what they served
//!       back through `TAPE_OBSERVE_FILE`;
//!     - everything the current code actually did is combined into an
//!       *observed* trace and diffed against the baseline.
//!
//! The output is one GitHub annotation per drift, e.g.
//! `::error title=tape · 第 4 步 tool call 参数变了::…`, plus the one-line
//! summary `第 4 步 tool call 参数变了；第 7 步最终答案漂移` and a markdown
//! table in `$GITHUB_STEP_SUMMARY`.

use crate::annotate;
use crate::diff::{self, DiffReport};
use crate::http::{self, ReplayServer, ReplayState};
use crate::model::*;
use crate::store::{self, Roots};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

pub struct CiOptions {
    pub new: Option<String>,
    pub command: Vec<String>,
    pub json: bool,
    pub github: bool,
    pub save_observed: bool,
    pub context: usize,
}

pub fn run_ci(roots: &Roots, baseline_ref: &str, opts: &CiOptions) -> i32 {
    let baseline = match load_or_error(roots, baseline_ref, "baseline") {
        Some(r) => r,
        None => return 2,
    };

    if let Some(new_ref) = &opts.new {
        if !opts.command.is_empty() {
            eprintln!("error: give either a NEW run or a `-- command`, not both");
            return 2;
        }
        let Some(b) = load_or_error(roots, new_ref, "new run") else {
            return 2;
        };
        let report = diff::diff_runs(&baseline, &b, opts.context);
        return emit(&report, &baseline.name, &b.name, opts, None);
    }

    if !opts.command.is_empty() {
        return run_replay_ci(roots, &baseline, opts);
    }

    // No command, no second run: validate the baseline and describe it.
    let interactions = http::interactions_from_run(&baseline);
    let mcp_requests = baseline
        .events
        .iter()
        .filter(|e| {
            e.layer_str() == "mcp" && e.dir.as_deref() == Some("c2s") && e.kind == "request"
        })
        .count();
    println!(
        "baseline: {} ({} steps: {}, source: {})",
        baseline.name,
        baseline.steps(),
        baseline.breakdown(),
        baseline.source.label()
    );
    println!(
        "replayable: {} HTTP/LLM exchange(s), {} MCP request(s)",
        interactions.len(),
        mcp_requests
    );
    if interactions.is_empty() && mcp_requests == 0 {
        eprintln!("error: nothing in this run can be replayed");
        return 2;
    }
    println!(
        "hint: tape ci {} -- <agent command>    # replay offline + annotate drift",
        baseline_ref
    );
    println!(
        "hint: tape ci {} <new-run>             # annotate the diff of two recordings",
        baseline_ref
    );
    0
}

fn load_or_error(roots: &Roots, ref_: &str, what: &str) -> Option<Run> {
    match store::load_ref(roots, ref_) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("error: cannot load {what} {ref_:?}: {e}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Replay + observe + diff
// ---------------------------------------------------------------------------

fn run_replay_ci(roots: &Roots, baseline: &Run, opts: &CiOptions) -> i32 {
    let observed_http: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
    let observe_file = std::env::temp_dir().join(format!(
        "tape-observe-{}-{}.jsonl",
        std::process::id(),
        store::unix_ms_now() as u64
    ));
    let _ = std::fs::remove_file(&observe_file);

    let interactions = http::interactions_from_run(baseline);
    let server = if !interactions.is_empty() {
        let sink = observed_http.clone();
        let cb: http::ObservedCallback = Arc::new(move |ev: Event| {
            sink.lock().unwrap_or_else(|p| p.into_inner()).push(ev);
        });
        let state = ReplayState::new(interactions.clone(), false, Some(cb));
        match ReplayServer::start("127.0.0.1:0", state) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("error: {e}");
                return 2;
            }
        }
    } else {
        None
    };

    let mut envs: Vec<(String, String)> = Vec::new();
    if let Some(srv) = &server {
        let base = format!("http://{}", srv.addr);
        envs.push(("ANTHROPIC_BASE_URL".into(), base.clone()));
        envs.push(("OPENAI_BASE_URL".into(), format!("{base}/v1")));
        envs.push(("OPENAI_API_BASE".into(), format!("{base}/v1")));
        envs.push(("TAPE_REPLAY_URL".into(), base));
    }
    envs.push((
        "TAPE_OBSERVE_FILE".into(),
        observe_file.display().to_string(),
    ));
    envs.push(("TAPE_REPLAY_RUN".into(), baseline.name.clone()));
    if let Ok(exe) = std::env::current_exe() {
        envs.push(("TAPE_BIN".into(), exe.display().to_string()));
    }

    match &server {
        Some(srv) => eprintln!(
            "tape: ci replay of '{}' — {} HTTP/LLM exchange(s) on http://{}; {} MCP event(s) replayable via `tape play {}`",
            baseline.name,
            interactions.len(),
            srv.addr,
            baseline.layer_count("mcp"),
            baseline.name
        ),
        None => eprintln!(
            "tape: ci replay of '{}' — no HTTP/LLM exchanges; relying on MCP replay via `tape play {}`",
            baseline.name, baseline.name
        ),
    }

    let child_result = spawn_agent(&opts.command, &envs, opts.json);
    let child = match child_result {
        Ok(c) => c,
        Err(e) => {
            if let Some(srv) = server {
                let _ = srv.stop();
            }
            eprintln!("error: {e}");
            return 2;
        }
    };
    let (child_code, captured) = wait_with_capture(child, opts.json);

    let stats = server.map(|srv| srv.stop());
    if let Some(st) = &stats {
        eprintln!(
            "[replay: served {} exact, {} repeated, {} miss(es), {} recorded exchange(s) never requested]",
            st.served, st.repeated, st.misses, st.unconsumed
        );
    }

    // Merge observed events: HTTP/LLM (in-process) + MCP (observe file from `tape play` children)
    let mut obs: Vec<Event> = observed_http
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    obs.extend(store::read_observed_file(&observe_file));
    let _ = std::fs::remove_file(&observe_file);

    let unix_of = |e: &Event| e.ts_unix_ms.unwrap_or(f64::MAX);
    obs.sort_by(|a, b| {
        unix_of(a)
            .partial_cmp(&unix_of(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let t0 = obs
        .iter()
        .filter_map(|e| e.ts_unix_ms)
        .fold(f64::MAX, f64::min);
    let t0 = if t0 == f64::MAX { 0.0 } else { t0 };
    for (i, ev) in obs.iter_mut().enumerate() {
        let ts = ev.ts_unix_ms.unwrap_or(t0);
        ev.ts_ms = round3((ts - t0).max(0.0));
        ev.ts_unix_ms = None;
        ev.v = UNIFIED_VERSION;
        ev.i = i;
    }

    let observed = Run {
        dir: None,
        name: format!("{}-observed", baseline.name),
        meta: json!({"observed": true}),
        events: obs,
        source: SourceFormat::Unified,
    };

    let mut observed_path: Option<PathBuf> = None;
    if opts.save_observed && !observed.events.is_empty() {
        let mut extra = Map::new();
        extra.insert("observed".into(), json!(true));
        extra.insert("baseline".into(), json!(baseline.name));
        if let Some(cc) = child_code {
            extra.insert("child_exit".into(), json!(cc));
        }
        match store::save_run(
            &roots.unified,
            &format!("ci-{}", baseline.name),
            &observed.events,
            extra,
        ) {
            Ok(p) => {
                eprintln!("tape: observed trace -> {}", p.display());
                observed_path = Some(p);
            }
            Err(e) => eprintln!("tape: warning: cannot save observed trace: {e}"),
        }
    }

    let report = diff::diff_runs(baseline, &observed, opts.context);
    let mut extra = Map::new();
    extra.insert("child_exit".into(), json!(child_code));
    extra.insert(
        "observed_run".into(),
        json!(observed_path.as_ref().map(|p| p.display().to_string())),
    );
    if let Some(st) = &stats {
        extra.insert(
            "replay".into(),
            json!({
                "served": st.served,
                "repeated": st.repeated,
                "misses": st.misses,
                "unconsumed": st.unconsumed,
                "drifts": st.drifts,
            }),
        );
    }
    if let Some((agent_stdout, agent_stderr)) = &captured {
        // --json mode: keep stdout valid JSON by capturing the agent's output
        extra.insert("agent_stdout".into(), json!(agent_stdout));
        extra.insert("agent_stderr".into(), json!(agent_stderr));
    }
    emit(
        &report,
        &baseline.name,
        &observed.name,
        opts,
        Some(Value::Object(extra)),
    )
}

// ---------------------------------------------------------------------------
// Output: human report + GitHub annotations + JSON
// ---------------------------------------------------------------------------

fn emit(
    report: &DiffReport,
    a_label: &str,
    b_label: &str,
    opts: &CiOptions,
    extra: Option<Value>,
) -> i32 {
    let child_code = extra
        .as_ref()
        .and_then(|e| e.get("child_exit"))
        .and_then(|v| v.as_i64());
    let mut exit = report.exit_code();
    if let Some(cc) = child_code {
        if cc != 0 && exit == 0 {
            exit = if cc > 0 && cc < 126 { cc as i32 } else { 1 };
        }
    }

    if opts.json {
        let mut j = report.to_json();
        if let (Some(m), Some(ex)) = (
            j.as_object_mut(),
            extra.as_ref().and_then(|v| v.as_object()),
        ) {
            for (k, v) in ex {
                m.insert(k.clone(), v.clone());
            }
            m.insert("exit_code".into(), json!(exit));
        }
        println!("{}", serde_json::to_string_pretty(&j).unwrap_or_default());
        return exit;
    }

    println!("{}", report.render());

    if opts.github {
        for line in annotate::annotations_for(report) {
            println!("{line}");
        }
        if let Some(cc) = child_code {
            if cc != 0 {
                println!(
                    "{}",
                    annotate::annotation(
                        "error",
                        "tape · agent 命令失败",
                        &format!("agent 命令在离线重放期间以退出码 {cc} 结束")
                    )
                );
            }
        }
        let md = annotate::step_summary_markdown(report, a_label, b_label);
        annotate::append_step_summary(&md);
    } else if annotate::in_github_actions() {
        // in Actions but the user did not ask for annotations: still fill the job summary
        let md = annotate::step_summary_markdown(report, a_label, b_label);
        annotate::append_step_summary(&md);
    }

    if let Some(cc) = child_code {
        if cc != 0 {
            eprintln!("tape: agent command exited with code {cc}");
        }
    }
    exit
}

// ---------------------------------------------------------------------------
// Spawning the agent command under replay
// ---------------------------------------------------------------------------

/// Wait for the agent; in capture mode (`--json`) collect its stdout/stderr
/// on reader threads so the JSON printed by `tape ci` stays valid.
fn wait_with_capture(mut child: Child, capture: bool) -> (Option<i32>, Option<(String, String)>) {
    if !capture {
        return (child.wait().ok().and_then(|s| s.code()), None);
    }
    use std::io::Read;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let code = child.wait().ok().and_then(|s| s.code());
    let so = out_thread.join().unwrap_or_default();
    let se = err_thread.join().unwrap_or_default();
    (code, Some((so, se)))
}

fn spawn_agent(
    command: &[String],
    envs: &[(String, String)],
    capture: bool,
) -> Result<Child, String> {
    if command.is_empty() {
        return Err("no command given after --".to_string());
    }
    let build = |program: &str, args: &[String]| {
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(Stdio::inherit());
        if capture {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    };
    match build(&command[0], &command[1..]).spawn() {
        Ok(child) => Ok(child),
        Err(first_err) => {
            #[cfg(windows)]
            {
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
