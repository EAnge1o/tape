<p align="center">
  <img src="docs/assets/banner.svg" alt="tape — Record once. Replay forever. Diff what drifted." width="920">
</p>

<p align="center">
  <a href="https://github.com/EAnge1o/tape/actions/workflows/ci.yml"><img src="https://github.com/EAnge1o/tape/actions/workflows/ci.yml/badge.svg" alt="ci"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-f5b83d.svg" alt="License: MIT"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/Rust-1.70%2B-f2883d.svg" alt="Rust"></a>
  <a href="https://eange1o.github.io/tape/"><img src="https://img.shields.io/badge/landing-page-efe6d0.svg" alt="Landing page"></a>
  <a href="docs/brand.md"><img src="https://img.shields.io/badge/brand-guide-b69cff.svg" alt="Brand guide"></a>
</p>

<h3 align="center">Record once. Replay forever. Diff what drifted.</h3>

<p align="center"><b>One binary, three layers, one timeline.</b> Record an agent run once (REC ⏺), replay it offline for free (PLAY ▶), diff exactly what drifted (⏩), and let a pull request fail with a GitHub annotation naming the step — <code>第 4 步 tool call 参数变了；第 7 步最终答案漂移</code>.</p>

`tape` is the Rust rewrite that merges three recorders into one:

| Layer | Before | Now |
| --- | --- | --- |
| **LLM** calls (OpenAI Chat / Responses, Anthropic, Gemini, Ollama — JSON and SSE) | [tapedeck](https://github.com/EAnge1o/tapedeck) | `tape rec` HTTP proxy → `llm` events |
| **MCP** sessions (JSON-RPC over stdio) | [mcptape](https://github.com/EAnge1o/mcptape) | `tape rec` stdio proxy → `mcp` events |
| **HTTP** APIs | [mocktape](https://github.com/EAnge1o/mocktape) | `tape rec` HTTP proxy → `http` events |

…and adds what none of them had: **`tape ci`** — replay a recorded run inside a PR offline, capture what the *current* code actually does, and emit GitHub annotations for every drift. Legacy `.tapedeck/runs`, `.mcptape/runs` and mocktape `cassettes/*.yaml` are read transparently, no conversion needed.

```text
.tape/runs/20261231-140047-demo-live/
  meta.json     layers, counts, upstream, server command
  trace.jsonl   one Event per line, schema v2 — llm + mcp + http on one ms clock
```

## Why not a cloud eval platform

| | Cloud observability / eval | **tape** |
| --- | --- | --- |
| Position | watch runs (dashboard) | **reproduce runs (recorder)** |
| Replay | re-calls models & tools (money, state changed) | **serves recorded answers, offline, $0** |
| Cross-layer | SDK-level spans, separate systems | **LLM call + MCP call aligned on one timeline** |
| PR regression | custom glue | **`tape ci` + GitHub annotations + job summary** |
| Data | uploaded to a third party | **local files you can commit and `cat`** |
| Legacy tapes | — | reads tapedeck / mcptape / mocktape as-is |

![tape demo: rec → report → tape ci, rendered from real command output](docs/demo.svg)

*(Rendered from real command output by [`scripts/make_demo_svg.py`](scripts/make_demo_svg.py) — not staged.)*

## Install

```bash
cargo install --path .          # → tape on PATH
# or
cargo build --release           # → target/release/tape
```

Prebuilt binaries for Linux (x86_64), macOS (Apple Silicon and Intel) and Windows (x86_64) are attached to [Releases](https://github.com/EAnge1o/tape/releases): unpack the archive for your platform and put `tape` on your `PATH`.

No C toolchain needed (pure-Rust dependencies). `http://` upstreams are forwarded over a built-in HTTP/1.1 client; `https://` upstreams are forwarded through the system `curl` binary (ships with Windows 10+, macOS and the GitHub-hosted runners).

## 60 seconds

### 1 · MCP — record a stdio server, replay it offline

```bash
# wrap any MCP server: the client talks to tape, tape talks to the real server
tape rec --name demo-stable -- python my_mcp_server.py      # (put tape between client and server)
tape play demo-stable                                       # tape *is* the server now — no child, no network
tape diff demo-stable demo-drift                            # exit 0 / 1 / 2
```

`tape rec -- <cmd>` is a transparent proxy: every JSON-RPC line is forwarded unchanged and filed — requests with `params`, responses with the raw `result`/`error` payload plus an echo of the request they answer (`for_method`, `for_params`), notifications in either direction. `tape play` matches incoming requests **by content, not position** (earliest unconsumed exchange with the same method + JSON-equal params, `initialize` leniently), so pipelined and parallel tool calls replay fine.

### 2 · LLM / HTTP — point the agent's base URL at the proxy

```bash
tape rec --name demo --listen 127.0.0.1:8787 --upstream https://api.anthropic.com
# in another terminal:
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 python my_agent.py
# OpenAI-style:  OPENAI_BASE_URL=http://127.0.0.1:8787/v1 ...
# Ctrl+C when done → .tape/runs/<stamp>-demo/
```

The proxy forwards everything to the upstream and files each exchange. Calls to LLM endpoints (`…/messages`, `…/chat/completions`, `…/completions`, `…/responses`, Gemini `…:generateContent`, Ollama `/api/chat`) become `llm` events with

* `input` — the request JSON (messages, tools, model, …),
* `output` — a **normalized answer** `{text, tool_calls?, stop_reason?}` (ids, timestamps and request ids dropped, so identical answers compare equal across recordings),
* `usage` — `{input_tokens, output_tokens}`,
* `request` / `response` — the raw exchange (SSE streams included) for byte-faithful replay.

Everything else becomes an `http` event. Secrets are never written: `authorization`, `x-api-key`, `api-key`, `cookie`, `user-agent`, … are filtered out of stored headers, and the proxy asks upstreams for `accept-encoding: identity` so bodies stay readable.

Replay:

```bash
tape play demo --listen 127.0.0.1:8787          # serve recorded answers; exact match by method+path+query+body
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 python my_agent.py
```

On a miss the closest recorded exchange is served and counted as drift (`--strict` returns `502 tape_replay_drift` instead). `--max-requests N` stops the server after N requests; exit code is `1` if anything missed/repeated, `2` if recorded exchanges were never requested, else `0`.

### 3 · Both layers, one trace — the cross-layer timeline

Run the HTTP proxy **and** the MCP stdio proxy in one `tape rec` process; LLM calls and MCP calls land in the same trace, ordered on one millisecond clock:

```bash
# the MCP client spawns `tape rec ... -- my_mcp_server.py`; the agent's LLM base URL points at the same process
MCP_SERVER_CMD='tape rec --name demo-live --listen 127.0.0.1:8787 \
  --upstream https://api.anthropic.com -- python my_mcp_server.py' \
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 python my_agent.py

tape report demo-live
```

```text
run .tape/runs\20261231-140047-demo-live  (name: demo-live, 9 steps: llm=2, mcp=7, source: tape)
  recorded_at: 2026-12-31T14:00:47Z
  upstream: http://127.0.0.1:9999
  server: python examples/demo_mcp_server.py
  protocol: 2025-06-18

   #        time  layer  what
   0        4.2ms  mcp    c2s request initialize
   1       59.2ms  mcp    s2c response initialize (55.1ms)
   2       59.6ms  mcp    c2s notification notifications/initialized
   3       59.8ms  mcp    c2s request tools/list
   4       59.9ms  mcp    s2c response tools/list (0.2ms)
   5      176.8ms  llm    model claude-sonnet-4-5 [in 42 / out 17 tok] -> I'll add them with the add tool. (1.7ms)
   6      177.9ms  mcp    c2s request tools/call add
   7      178.1ms  mcp    s2c response tools/call (0.2ms)
   8      199.7ms  llm    model claude-sonnet-4-5 [in 42 / out 17 tok] -> The answer is 5. (1.3ms)
```

*(real output of `examples/demo_agent.py` driven through `tape rec` against `examples/mock_llm_server.py`)*

Replay both layers offline: `tape play demo-live --listen 127.0.0.1:8788` for HTTP/LLM plus `tape play demo-live` as the MCP server command.

### 4 · `tape ci` — replay in a PR and annotate the drift

```bash
tape ci demo-live -- python my_agent.py          # run the agent offline against the tape, diff, annotate
tape ci demo-live demo-drifted                    # or diff two recorded runs
```

With a command, `tape ci`:

1. starts an in-process HTTP/LLM replay server on an ephemeral port and runs the command with
   `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, `OPENAI_API_BASE`, `TAPE_REPLAY_URL` pointed at it,
   plus `TAPE_REPLAY_RUN`, `TAPE_OBSERVE_FILE` and `TAPE_BIN`;
2. MCP servers configured as `tape play <run>` (or anything reading `TAPE_REPLAY_RUN`) report what they served back through `TAPE_OBSERVE_FILE`;
3. merges everything the current code actually did into an **observed** trace, diffs it against the baseline **per layer**, and prints one GitHub workflow command per drift plus the one-line summary.

Real output of a drifted run (`AGENT_TOOL_ARGS=2,4 tape ci demo-live --github -- python examples/demo_agent.py`):

```text
summary: 第 6 步 tool call 参数变了；第 8 步最终答案漂移

step 6  [mcp]  tool call 参数变了
  add: 参数变化字段: b
  A: {"a":2,"b":3}
  B: {"a":2,"b":4}

step 8  [llm]  最终答案漂移
  最终回答变了: "The answer is 5." → "I'll add them with the add tool."

exit: 1 (content drift)
::error title=tape · 第 6 步 tool call 参数变了::add: 参数变化字段: b%0AA: {"a":2,"b":3}%0AB: {"a":2,"b":4}
::error title=tape · 第 8 步最终答案漂移::最终回答变了: "The answer is 5." → "I'll add them with the add tool."%0A...
```

* one `::error title=tape · 第 N 步 …::` annotation per drift (escaped per the Actions runner rules),
* the summary sentence `第 4 步 tool call 参数变了；第 7 步最终答案漂移` (in the report and as the heading),
* a markdown table appended to `$GITHUB_STEP_SUMMARY`,
* `--json`: `{same, structural, exit_code, summary, drifts:[{step, layer, code, title, structural, detail, a, b}], replay:{…}, agent_stdout, agent_stderr}` — stdout stays valid JSON (the agent's output is captured into the JSON),
* `--no-save` skips saving the observed trace (saved as `.tape/runs/<stamp>-ci-<name>` by default).

Annotations are emitted when `GITHUB_ACTIONS=true` or `--github` is passed.

#### GitHub Action

```yaml
# .github/workflows/agent-regression.yml
- uses: actions/checkout@v4
- uses: actions/setup-python@v5
  with: { python-version: "3.12" }
- run: pip install -r requirements.txt
- uses: EAnge1o/tape@main
  with:
    run: demo-live                  # name under .tape/runs (or a path)
    command: python agent.py        # runs offline against the tape
```

`action.yml` builds the binary with cargo (or uses `tape-bin` if you pass a prebuilt one) and runs `tape ci`. A full sample lives in [examples/github-workflow.yml](examples/github-workflow.yml).

### How drift is defined

Alignment is **per layer**, because each layer drifts differently:

| Layer | Matching | Content drift (exit 1) | Structural drift (exit 2) |
| --- | --- | --- | --- |
| `llm` (and legacy tapedeck `tool` / `mark`) | positional: k-th call vs k-th call | `LLM 请求变了` (changed request fields listed), `LLM 输出漂移`, `最终答案漂移` for the last model call, `调用报错变化` | `LLM 调用变了` (model/name), `多出 LLM 调用`, `缺少 LLM 调用` |
| `mcp` | content: earliest unconsumed same method + JSON-equal params (`initialize` lenient) | `tool call 参数变了` (tool + changed argument fields), `tool call 变了`, `tool 结果变了`, `MCP 调用参数变了` | `多出 MCP 调用`, `录制中的 MCP 调用未发生` |
| `http` | interaction key: method + normalized path + canonical query + body fingerprint | `HTTP 请求变了`, `HTTP 响应变了` | `多出 HTTP 请求`, `录制中的 HTTP 请求未发生` |

Only the first divergence per layer is reported (like tapedeck), so a single broken step doesn't cascade into noise; with three layers you still get up to one annotation per layer — e.g. a tool-call drift plus the final-answer drift it caused.

Exit codes everywhere: `0` identical · `1` content drift · `2` structural drift (for `play`, also unreplayable/unconsumed recordings). `tape ci` additionally propagates a non-zero agent exit code when there is no drift.

## Commands

```text
tape rec [--name NAME] [--listen ADDR --upstream URL] [--max-requests N] [-- CMD...]
tape play RUN [--lenient] [--strict] [--listen ADDR] [--stdio] [--max-requests N]
tape diff A B [--context N] [--json]
tape ci BASELINE [NEW] [--json] [--github] [--no-save] [--context N] [-- CMD...]
tape ls [--json]
tape report RUN [--json]          # the cross-layer timeline
```

`RUN` is a run name (newest match wins with a note), a directory, or a mocktape `.yaml` cassette. `--root DIR` (global) changes the unified runs root (default `.tape/runs`).

`tape play RUN` serves MCP over stdio by default; add `--listen ADDR` for the HTTP/LLM replay server, and `--stdio` too to serve both from one process. `--lenient` (MCP) serves the next recorded exchange on drift.

## Trace format

```
.tape/runs/<YYYYMMDD-HHMMSS>-<name>/
  meta.json    {schema: 2, tape_version, name, recorded_at, host, layers, events, counts,
                warnings, upstream?, server_command?, protocol_version?, server_info?, client_info?}
  trace.jsonl  one Event per line
```

Every event carries `v` (2), `i` (step index), `layer` (`llm` | `mcp` | `http` | `tool` | `mark`), `kind`, `ts_ms` (ms since the recording started — the cross-layer clock) and `wall_ms`. Layer-specific fields:

```jsonc
// llm — a model call
{"v":2,"i":5,"layer":"llm","kind":"model","name":"claude-sonnet-4-5","ts_ms":176.8,"wall_ms":1.7,
 "input":{"model":"claude-sonnet-4-5","max_tokens":256,"messages":[…],"tools":[…]},
 "output":{"text":"I'll add them with the add tool.","stop_reason":"tool_use",
           "tool_calls":[{"name":"add","arguments":{"a":2,"b":3}}]},
 "usage":{"input_tokens":42,"output_tokens":17},
 "request":{"method":"POST","path":"/v1/messages","query":{},"headers":{"anthropic-version":"2023-06-01"},
            "body":{…},"body_encoding":"json"},
 "response":{"status":200,"headers":{"content-type":"application/json"},"body":{…},"body_encoding":"json"}}

// mcp — a JSON-RPC message (mcptape shape)
{"v":2,"i":6,"layer":"mcp","kind":"request","ts_ms":177.9,"dir":"c2s","id":3,
 "method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}
{"v":2,"i":7,"layer":"mcp","kind":"response","ts_ms":178.1,"wall_ms":0.2,"dir":"s2c","id":3,
 "payload":{"result":{"content":[{"type":"text","text":"5"}]}},
 "for_method":"tools/call","for_params":{"name":"add","arguments":{"a":2,"b":3}}}

// http — any other exchange
{"v":2,"i":0,"layer":"http","kind":"exchange","name":"GET /users","ts_ms":0.0,
 "request":{"method":"GET","path":"/users","query":{"page":"1"},"headers":{…},"body_encoding":"none"},
 "response":{"status":200,"headers":{"content-type":"application/json"},"body":{…},"body_encoding":"json"}}
```

Bodies are `json` (readable), `text` (SSE streams, text/*), `base64` (binary) or `none`. The recorder appends and flushes each event the moment it happens, so a killed session still leaves a valid trace.

## Legacy compatibility

`tape ls / diff / play / ci` resolve names across `.tape/runs`, `.tapedeck/runs`, `.mcptape/runs` and `cassettes/*.yaml`:

* **tapedeck** v1 traces (`.tapedeck/runs/<stamp>-<name>/trace.jsonl`, `kind: model|tool|mark`) → `llm` / `tool` / `mark` layers, step numbers preserved. `tape diff demo-stable demo-drift` gives the same first divergence (and the `最终答案漂移` wording).
* **mcptape** v1 traces (`.mcptape/runs/…`, `dir/kind/method/id/params/payload/for_method/for_params`) → `mcp` layer; `tape play` replays them over stdio unchanged.
* **mocktape** YAML cassettes (`version: 1`, `interactions: [{request, response}]`) → `http` events (LLM endpoints are classified into `llm`); `tape play cassettes/api.yaml --listen ADDR` is a drop-in replay server.

New recordings are always written in the unified v2 format under `.tape/runs`.

## Limitations & roadmap

* HTTPS upstreams need `curl` on PATH (HTTP/1.1 only; no HTTP/2, no redirect following — `3xx` is recorded and replayed as-is).
* LLM streaming is buffered by the recording proxy and replayed as a whole body (SSE bytes are preserved, so streaming clients still parse it).
* Responses are stored uncompressed (`accept-encoding: identity` is forced upstream).
* `tape ci` annotations have no `file=`/`line=` — the trace knows steps, not source locations.
* MCP replay cannot impersonate the client for server-initiated requests (sampling/elicitation); such runs are rejected for `play` with exit 2 (diff still works).

## Development

```bash
cargo test          # 34 unit tests + 5 end-to-end tests (python3 used for the example fixtures; skipped if absent)
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

`examples/` holds the fixtures used by the tests and the README: `mock_llm_server.py` (deterministic Anthropic/OpenAI upstream, JSON + SSE), `demo_mcp_server.py`, `demo_mcp_client.py`, `demo_agent.py` (a two-layer agent).

## Brand

- Landing page: <https://eange1o.github.io/tape/>
- Brand guide: [docs/brand.md](docs/brand.md) — palette, typography, the mark, the three-lane graphic, voice
- Assets: [docs/assets/](docs/assets/) — `mark.svg`, `logo.svg`, `banner.svg`, `social.svg`, `favicon.svg`

## License

MIT
