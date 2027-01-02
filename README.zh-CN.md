<p align="center">
  <img src="docs/assets/banner.svg" alt="tape — 录一次，永久离线重放，精确 diff 出漂移" width="920">
</p>

<p align="center">
  <a href="https://github.com/EAnge1o/tape/actions/workflows/ci.yml"><img src="https://github.com/EAnge1o/tape/actions/workflows/ci.yml/badge.svg" alt="ci"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-f5b83d.svg" alt="License: MIT"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/Rust-1.70%2B-f2883d.svg" alt="Rust"></a>
  <a href="https://eange1o.github.io/tape/"><img src="https://img.shields.io/badge/landing-page-efe6d0.svg" alt="Landing page"></a>
  <a href="docs/brand.md"><img src="https://img.shields.io/badge/brand-guide-b69cff.svg" alt="品牌规范"></a>
</p>

<h3 align="center">录一次，永久离线重放，精确 diff 出漂移。</h3>

<p align="center"><b>一个二进制，三层，一条时间线。</b> 把一次 agent 运行录下来（REC ⏺），之后离线免费重放（PLAY ▶），精确 diff 出哪里漂移了（⏩），并让 PR 直接收到点名步骤的 GitHub annotation —— <code>第 4 步 tool call 参数变了；第 7 步最终答案漂移</code>。</p>

`tape` 是把三个录制器合并成一个 Rust 二进制的重写版：

| 层 | 之前 | 现在 |
| --- | --- | --- |
| **LLM** 调用（OpenAI Chat / Responses、Anthropic、Gemini、Ollama，JSON 与 SSE 流式） | [tapedeck](https://github.com/EAnge1o/tapedeck) | `tape rec` HTTP 代理 → `llm` 事件 |
| **MCP** 会话（stdio 上的 JSON-RPC） | [mcptape](https://github.com/EAnge1o/mcptape) | `tape rec` stdio 代理 → `mcp` 事件 |
| **HTTP** API | [mocktape](https://github.com/EAnge1o/mocktape) | `tape rec` HTTP 代理 → `http` 事件 |

并补上三者都没有的东西：**`tape ci`** —— 在 PR 里离线重放录制好的运行，捕获当前代码实际做了什么，对每一处漂移输出 GitHub annotation。旧版 `.tapedeck/runs`、`.mcptape/runs` 与 mocktape `cassettes/*.yaml` 无需转换、直接可读。

```text
.tape/runs/20261231-140047-demo-live/
  meta.json     layers、counts、upstream、server command
  trace.jsonl   每行一个 Event，schema v2 —— llm + mcp + http 共用同一条毫秒时钟
```

## 为什么不是云端评测平台

| | 云端可观测 / 评测平台 | **tape** |
| --- | --- | --- |
| 定位 | 看运行（仪表盘） | **复现运行（录制器）** |
| 回放 | 重新调模型和工具（花钱、状态已变） | **回放录制好的答案，离线、$0** |
| 跨层 | SDK 级 span，各系统分离 | **LLM 调用与 MCP 调用对齐在同一条时间线** |
| PR 回归 | 自己写胶水 | **`tape ci` + GitHub annotations + job summary** |
| 数据 | 上传第三方 | **本地文件，可 commit、可 `cat`** |
| 旧磁带 | — | 直接读 tapedeck / mcptape / mocktape |

![tape 演示：rec → report → tape ci，由真实命令输出渲染](docs/demo.svg)

*（由 [`scripts/make_demo_svg.py`](scripts/make_demo_svg.py) 从真实命令输出渲染而成，不是摆拍。）*

## 安装

```bash
cargo install --path .          # → PATH 里多一个 tape
# 或
cargo build --release           # → target/release/tape
```

[Releases](https://github.com/EAnge1o/tape/releases) 附有预编译二进制：Linux（x86_64）、macOS（Apple Silicon 与 Intel）、Windows（x86_64）；解压对应压缩包，把 `tape` 放进 `PATH` 即可。

纯 Rust 依赖，不需要 C 工具链。`http://` 上游走内置 HTTP/1.1 客户端；`https://` 上游走系统 `curl`（Windows 10+、macOS、GitHub 托管 runner 都自带）。

## 60 秒上手

### 1 · MCP —— 录制 stdio 服务器，离线回放

```bash
tape rec --name demo-stable -- python my_mcp_server.py      # 把 tape 夹在客户端和服务器之间
tape play demo-stable                                       # tape 就是服务器：无子进程、无网络
tape diff demo-stable demo-drift                            # 退出码 0 / 1 / 2
```

`tape rec -- <cmd>` 是透明代理：每行 JSON-RPC 原样转发并归档 —— request 带 `params`；response 带原始 `result`/`error` 以及所应答请求的回显（`for_method`、`for_params`）；两个方向的 notification 都记。`tape play` **按内容而不是位置**匹配（最早一条未消费的、method 相同且 params JSON 相等的交换；`initialize` 宽松匹配），所以并发、流水线式的工具调用也能正常回放。

### 2 · LLM / HTTP —— 把 agent 的 base URL 指到代理

```bash
tape rec --name demo --listen 127.0.0.1:8787 --upstream https://api.anthropic.com
# 另一个终端：
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 python my_agent.py
# OpenAI 风格：OPENAI_BASE_URL=http://127.0.0.1:8787/v1 ...
# 结束后 Ctrl+C → .tape/runs/<stamp>-demo/
```

代理把一切转发给上游并归档每次交换。命中 LLM 端点（`…/messages`、`…/chat/completions`、`…/completions`、`…/responses`、Gemini `…:generateContent`、Ollama `/api/chat`）的请求成为 `llm` 事件：

* `input` —— 请求 JSON（messages、tools、model…）；
* `output` —— **归一化后的答案** `{text, tool_calls?, stop_reason?}`（去掉 id、时间戳、request id，所以不同录制里相同的答案比较相等）；
* `usage` —— `{input_tokens, output_tokens}`；
* `request` / `response` —— 原始交换（含 SSE 流），用于字节级忠实回放。

其余请求成为 `http` 事件。密钥绝不落盘：`authorization`、`x-api-key`、`api-key`、`cookie`、`user-agent` 等都会从存储的 header 里过滤掉；代理向上游要 `accept-encoding: identity`，保证 body 可读。

回放：

```bash
tape play demo --listen 127.0.0.1:8787          # 按 method+path+query+body 精确匹配，返回录制答案
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 python my_agent.py
```

未命中时返回最接近的一条录制并记为漂移（`--strict` 则返回 `502 tape_replay_drift`）。`--max-requests N` 在 N 个请求后自动停止；退出码：有未命中/重复调用 → `1`，有录制交换从未被请求 → `2`，否则 `0`。

### 3 · 两层合一，一条 trace —— 跨层时间线

在同一个 `tape rec` 进程里同时跑 HTTP 代理和 MCP stdio 代理；LLM 调用和 MCP 调用落在同一条 trace 里，按同一条毫秒时钟排序：

```bash
# MCP 客户端启动 `tape rec ... -- my_mcp_server.py`；agent 的 LLM base URL 指向同一个进程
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

*（`examples/demo_agent.py` 经 `tape rec` 打到 `examples/mock_llm_server.py` 的真实输出）*

两层都离线回放：`tape play demo-live --listen 127.0.0.1:8788` 管 HTTP/LLM，MCP 服务器命令写 `tape play demo-live`。

### 4 · `tape ci` —— 在 PR 里重放并标注漂移

```bash
tape ci demo-live -- python my_agent.py          # 离线重放运行 agent → 捕获 observed → diff → 标注
tape ci demo-live demo-drifted                    # 或直接对比两次录制
```

带命令时，`tape ci`：

1. 在进程内起一个 HTTP/LLM 回放服务器（临时端口），用 `ANTHROPIC_BASE_URL`、`OPENAI_BASE_URL`、`OPENAI_API_BASE`、`TAPE_REPLAY_URL` 指向它来运行命令，并注入 `TAPE_REPLAY_RUN`、`TAPE_OBSERVE_FILE`、`TAPE_BIN`；
2. 配置成 `tape play <run>`（或读取 `TAPE_REPLAY_RUN`）的 MCP 服务器通过 `TAPE_OBSERVE_FILE` 回报它实际服务了什么；
3. 把当前代码实际做的事合并成 **observed** trace，与基线**按层** diff，每处漂移打印一行 GitHub workflow command，外加一行摘要。

真实漂移输出（`AGENT_TOOL_ARGS=2,4 tape ci demo-live --github -- python examples/demo_agent.py`）：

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

* 每处漂移一条 `::error title=tape · 第 N 步 …::` annotation（按 Actions runner 规则转义）；
* 摘要句 `第 4 步 tool call 参数变了；第 7 步最终答案漂移`（报告里与标题里都有）；
* 向 `$GITHUB_STEP_SUMMARY` 追加 markdown 表格；
* `--json`：`{same, structural, exit_code, summary, drifts:[{step, layer, code, title, structural, detail, a, b}], replay:{…}, agent_stdout, agent_stderr}` —— stdout 保持合法 JSON（agent 的输出被捕获进 JSON）；
* `--no-save` 不保存 observed trace（默认保存到 `.tape/runs/<stamp>-ci-<name>`）。

`GITHUB_ACTIONS=true` 或传 `--github` 时输出 annotations。

#### GitHub Action

```yaml
# .github/workflows/agent-regression.yml
- uses: actions/checkout@v4
- uses: actions/setup-python@v5
  with: { python-version: "3.12" }
- run: pip install -r requirements.txt
- uses: EAnge1o/tape@main
  with:
    run: demo-live                  # .tape/runs 下的名字（或路径）
    command: python agent.py        # 离线对着磁带运行
```

`action.yml` 用 cargo 构建二进制（或传 `tape-bin` 用预编译版本）并执行 `tape ci`。完整示例见 [examples/github-workflow.yml](examples/github-workflow.yml)。

### 漂移的判定

对齐是**按层**的，因为每层漂移方式不同：

| 层 | 匹配方式 | 内容漂移（exit 1） | 结构漂移（exit 2） |
| --- | --- | --- | --- |
| `llm`（及旧 tapedeck 的 `tool` / `mark`） | 按位置：第 k 次调用对第 k 次调用 | `LLM 请求变了`（列出变化的字段）、`LLM 输出漂移`、最后一次模型调用为 `最终答案漂移`、`调用报错变化` | `LLM 调用变了`（模型/名字）、`多出 LLM 调用`、`缺少 LLM 调用` |
| `mcp` | 按内容：最早一条未消费的同 method + JSON 相等 params（`initialize` 宽松） | `tool call 参数变了`（工具名 + 变化的参数字段）、`tool call 变了`、`tool 结果变了`、`MCP 调用参数变了` | `多出 MCP 调用`、`录制中的 MCP 调用未发生` |
| `http` | 交互键：method + 规范化 path + 规范化 query + body 指纹 | `HTTP 请求变了`、`HTTP 响应变了` | `多出 HTTP 请求`、`录制中的 HTTP 请求未发生` |

每层只报第一处分歧（和 tapedeck 一样），避免一个坏步骤引发级联噪音；三层合起来最多每层一条 annotation —— 比如工具调用漂移 + 它导致的最终答案漂移。

退出码统一：`0` 相同 · `1` 内容漂移 · `2` 结构漂移（`play` 里还包括不可回放/未消费的录制）。`tape ci` 在无漂移但 agent 退出码非零时透传 agent 的退出码。

## 命令

```text
tape rec [--name NAME] [--listen ADDR --upstream URL] [--max-requests N] [-- CMD...]
tape play RUN [--lenient] [--strict] [--listen ADDR] [--stdio] [--max-requests N]
tape diff A B [--context N] [--json]
tape ci BASELINE [NEW] [--json] [--github] [--no-save] [--context N] [-- CMD...]
tape ls [--json]
tape report RUN [--json]          # 跨层时间线
```

`RUN` 可以是 run 名（多个匹配时取最新并提示）、目录、或 mocktape `.yaml` cassette。全局 `--root DIR` 改统一 runs 根目录（默认 `.tape/runs`）。

`tape play RUN` 默认以 stdio 提供 MCP 回放；加 `--listen ADDR` 起 HTTP/LLM 回放服务器；再加 `--stdio` 则同一进程两者都提供。`--lenient`（MCP）在漂移时回放下一条录制交换。

## Trace 格式

```
.tape/runs/<YYYYMMDD-HHMMSS>-<name>/
  meta.json    {schema: 2, tape_version, name, recorded_at, host, layers, events, counts,
                warnings, upstream?, server_command?, protocol_version?, server_info?, client_info?}
  trace.jsonl  每行一个 Event
```

每个事件都有 `v`（2）、`i`（步骤序号）、`layer`（`llm` | `mcp` | `http` | `tool` | `mark`）、`kind`、`ts_ms`（相对录制开始的毫秒 —— 跨层时钟）、`wall_ms`。各层字段：

```jsonc
// llm —— 一次模型调用
{"v":2,"i":5,"layer":"llm","kind":"model","name":"claude-sonnet-4-5","ts_ms":176.8,"wall_ms":1.7,
 "input":{"model":"claude-sonnet-4-5","max_tokens":256,"messages":[…],"tools":[…]},
 "output":{"text":"I'll add them with the add tool.","stop_reason":"tool_use",
           "tool_calls":[{"name":"add","arguments":{"a":2,"b":3}}]},
 "usage":{"input_tokens":42,"output_tokens":17},
 "request":{"method":"POST","path":"/v1/messages","query":{},"headers":{"anthropic-version":"2023-06-01"},
            "body":{…},"body_encoding":"json"},
 "response":{"status":200,"headers":{"content-type":"application/json"},"body":{…},"body_encoding":"json"}}

// mcp —— 一条 JSON-RPC 消息（mcptape 形状）
{"v":2,"i":6,"layer":"mcp","kind":"request","ts_ms":177.9,"dir":"c2s","id":3,
 "method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}
{"v":2,"i":7,"layer":"mcp","kind":"response","ts_ms":178.1,"wall_ms":0.2,"dir":"s2c","id":3,
 "payload":{"result":{"content":[{"type":"text","text":"5"}]}},
 "for_method":"tools/call","for_params":{"name":"add","arguments":{"a":2,"b":3}}}

// http —— 其他任意交换
{"v":2,"i":0,"layer":"http","kind":"exchange","name":"GET /users","ts_ms":0.0,
 "request":{"method":"GET","path":"/users","query":{"page":"1"},"headers":{…},"body_encoding":"none"},
 "response":{"status":200,"headers":{"content-type":"application/json"},"body":{…},"body_encoding":"json"}}
```

body 编码：`json`（可读）、`text`（SSE 流、text/*）、`base64`（二进制）、`none`。录制器每产生一个事件就追加并 flush，进程被强杀也留下合法 trace。

## 旧格式兼容

`tape ls / diff / play / ci` 会在 `.tape/runs`、`.tapedeck/runs`、`.mcptape/runs`、`cassettes/*.yaml` 里解析名字：

* **tapedeck** v1 trace（`.tapedeck/runs/<stamp>-<name>/trace.jsonl`，`kind: model|tool|mark`）→ `llm` / `tool` / `mark` 层，步骤编号保持。`tape diff demo-stable demo-drift` 给出同样的第一处分歧（并用 `最终答案漂移` 的措辞）。
* **mcptape** v1 trace（`.mcptape/runs/…`，`dir/kind/method/id/params/payload/for_method/for_params`）→ `mcp` 层；`tape play` 原样经 stdio 回放。
* **mocktape** YAML cassette（`version: 1`，`interactions: [{request, response}]`）→ `http` 事件（LLM 端点会归入 `llm`）；`tape play cassettes/api.yaml --listen ADDR` 可直接当回放服务器。

新录制一律写入 `.tape/runs` 下的统一 v2 格式。

## 限制与路线图

* HTTPS 上游需要 PATH 里有 `curl`（仅 HTTP/1.1；不跟随重定向 —— 3xx 原样录制和回放）。
* 录制代理对 LLM 流式响应做整包缓冲后回放（SSE 字节保留，流式客户端仍能解析）。
* 响应以未压缩形式存储（强制向上游要 `accept-encoding: identity`）。
* `tape ci` 的 annotation 没有 `file=`/`line=` —— trace 知道步骤，不知道源码位置。
* MCP 回放无法冒充客户端应答服务器发起的请求（sampling/elicitation）；这类录制 `play` 直接以退出码 2 拒绝（diff 仍可用）。

## 开发

```bash
cargo test          # 34 个单元测试 + 5 个端到端测试（示例夹具需要 python3；没有则自动跳过）
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

`examples/` 里是测试与 README 用的夹具：`mock_llm_server.py`（确定性的 Anthropic/OpenAI 上游，JSON + SSE）、`demo_mcp_server.py`、`demo_mcp_client.py`、`demo_agent.py`（一个两层 agent）。

## 品牌

- 落地页：<https://eange1o.github.io/tape/>
- 品牌规范：[docs/brand.md](docs/brand.md) —— 配色、字体、标志、三层时间线图形、文案口吻
- 品牌资产：[docs/assets/](docs/assets/) —— `mark.svg`、`logo.svg`、`banner.svg`、`social.svg`、`favicon.svg`

## License

MIT
