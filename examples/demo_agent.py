#!/usr/bin/env python3
"""A small two-layer demo agent for `tape`: one LLM call flow + one MCP tool call.

    # 1. live: mock upstream + tape recording proxy in front of it
    python examples/mock_llm_server.py 9999 &
    MCP_SERVER_CMD="tape rec --name demo --listen 127.0.0.1:8787 --upstream http://127.0.0.1:9999 -- python examples/demo_mcp_server.py" \
    LLM_BASE_URL=http://127.0.0.1:8787 \
    python examples/demo_agent.py

    # 2. offline replay (no upstream, no real MCP server)
    tape play demo --listen 127.0.0.1:8788 --max-requests 2 &
    MCP_SERVER_CMD="tape play demo" LLM_BASE_URL=http://127.0.0.1:8788 \
    python examples/demo_agent.py

    # 3. CI: replay + annotate drift
    tape ci demo -- python examples/demo_agent.py

Environment
  LLM_PROVIDER    anthropic (default) | openai
  LLM_BASE_URL    anthropic: base (…/v1/messages appended); openai: base incl. /v1
                  defaults: ANTHROPIC_BASE_URL / OPENAI_BASE_URL / http://127.0.0.1:8787
  LLM_MODEL       default claude-sonnet-4-5 / gpt-4o-mini
  LLM_STREAM      "1" -> stream=true (SSE)
  MCP_SERVER_CMD  command that speaks MCP over stdio
                  default: `tape play $TAPE_REPLAY_RUN` when replaying, else the demo server
  AGENT_ADD       "a,b" numbers for the add tool (default 2,3) — change it to simulate drift
  AGENT_TOOL_ARGS "a,b" override the arguments the agent passes to the MCP tool call
                  (same LLM request, different tool call — simulates agent-code drift)
  AGENT_SYSTEM    optional system prompt (changing it changes the LLM request)
"""
from __future__ import annotations

import json
import os
import shlex
import subprocess
import sys
import urllib.request


def log(msg: str) -> None:
    print(msg, flush=True)


def split_cmd(s: str) -> list[str]:
    """Split MCP_SERVER_CMD; on Windows keep backslashes and strip the quotes shlex leaves."""
    parts = shlex.split(s, posix=(os.name != "nt"))
    if os.name == "nt":
        parts = [p[1:-1] if len(p) >= 2 and p[0] == '"' and p[-1] == '"' else p for p in parts]
    return parts


# ---------------------------------------------------------------------------
# MCP stdio client
# ---------------------------------------------------------------------------

class McpClient:
    def __init__(self, cmd: list[str]):
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=None, text=True, encoding="utf-8")
        self.next_id = 0

    def request(self, method: str, params: dict | None = None) -> dict:
        self.next_id += 1
        msg = {"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params or {}}
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError(f"MCP server closed during {method}")
            reply = json.loads(line)
            if reply.get("id") == self.next_id:
                return reply

    def notify(self, method: str, params: dict | None = None) -> None:
        msg = {"jsonrpc": "2.0", "method": method, "params": params or {}}
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()

    def close(self) -> None:
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


# ---------------------------------------------------------------------------
# LLM HTTP call (Anthropic messages / OpenAI chat completions, JSON or SSE)
# ---------------------------------------------------------------------------

def post_json(url: str, payload: dict, headers: dict) -> tuple[int, str, str]:
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, method="POST")
    for k, v in headers.items():
        req.add_header(k, v)
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.status, resp.headers.get("content-type", ""), resp.read().decode("utf-8")


def parse_sse_json(text: str) -> list[dict]:
    events, buf = [], []
    for line in text.splitlines():
        if line.startswith("data:"):
            buf.append(line[5:].strip())
        elif not line.strip() and buf:
            raw = "\n".join(buf)
            buf = []
            if raw != "[DONE]":
                try:
                    events.append(json.loads(raw))
                except ValueError:
                    pass
    if buf:
        raw = "\n".join(buf)
        if raw != "[DONE]":
            try:
                events.append(json.loads(raw))
            except ValueError:
                pass
    return events


def anthropic_call(base: str, model: str, messages: list, tools: list, stream: bool, system: str | None):
    payload = {"model": model, "max_tokens": 256, "messages": messages, "tools": tools}
    if stream:
        payload["stream"] = True
    if system:
        payload["system"] = system
    headers = {
        "content-type": "application/json",
        "anthropic-version": "2023-06-01",
        "x-api-key": "sk-ant-demo-secret-should-never-be-recorded",
    }
    status, ctype, text = post_json(base.rstrip("/") + "/v1/messages", payload, headers)
    text_parts, tool_uses, stop = [], [], None
    if "text/event-stream" in ctype:
        blocks: dict[int, dict] = {}
        for ev in parse_sse_json(text):
            ty = ev.get("type")
            if ty == "content_block_start":
                cb = ev.get("content_block") or {}
                blocks[ev.get("index", 0)] = {"type": cb.get("type"), "name": cb.get("name"), "id": cb.get("id"), "text": "", "json": ""}
            elif ty == "content_block_delta":
                b = blocks.setdefault(ev.get("index", 0), {"type": "text", "text": "", "json": ""})
                d = ev.get("delta") or {}
                if d.get("type") == "text_delta":
                    b["text"] += d.get("text", "")
                elif d.get("type") == "input_json_delta":
                    b["json"] += d.get("partial_json", "")
            elif ty == "message_delta":
                stop = (ev.get("delta") or {}).get("stop_reason")
        for idx in sorted(blocks):
            b = blocks[idx]
            if b["type"] == "text" and b["text"]:
                text_parts.append(b["text"])
            elif b["type"] == "tool_use":
                tool_uses.append({"id": b["id"], "name": b["name"], "input": json.loads(b["json"] or "{}")})
        content = []
        for idx in sorted(blocks):
            b = blocks[idx]
            if b["type"] == "text":
                content.append({"type": "text", "text": b["text"]})
            elif b["type"] == "tool_use":
                content.append({"type": "tool_use", "id": b["id"], "name": b["name"], "input": json.loads(b["json"] or "{}")})
    else:
        data = json.loads(text)
        stop = data.get("stop_reason")
        content = data.get("content") or []
        for b in content:
            if b.get("type") == "text":
                text_parts.append(b.get("text", ""))
            elif b.get("type") == "tool_use":
                tool_uses.append({"id": b.get("id"), "name": b.get("name"), "input": b.get("input") or {}})
    return {"text": "".join(text_parts), "tool_uses": tool_uses, "stop": stop, "content": content}


def openai_call(base: str, model: str, messages: list, tools: list, stream: bool, system: str | None):
    payload = {"model": model, "messages": messages, "tools": tools}
    if system:
        payload["messages"] = [{"role": "system", "content": system}] + messages
    if stream:
        payload["stream"] = True
        payload["stream_options"] = {"include_usage": True}
    headers = {
        "content-type": "application/json",
        "authorization": "Bearer sk-demo-secret-should-never-be-recorded",
    }
    status, ctype, text = post_json(base.rstrip("/") + "/chat/completions", payload, headers)
    text_parts, tool_uses, stop = [], [], None
    message = None
    if "text/event-stream" in ctype:
        acc: dict[int, dict] = {}
        for chunk in parse_sse_json(text):
            for ch in chunk.get("choices") or []:
                d = ch.get("delta") or {}
                if d.get("content"):
                    text_parts.append(d["content"])
                for tc in d.get("tool_calls") or []:
                    a = acc.setdefault(tc.get("index", 0), {"id": "", "name": "", "args": ""})
                    if tc.get("id"):
                        a["id"] = tc["id"]
                    fn = tc.get("function") or {}
                    if fn.get("name"):
                        a["name"] = fn["name"]
                    if fn.get("arguments"):
                        a["args"] += fn["arguments"]
                if ch.get("finish_reason"):
                    stop = ch["finish_reason"]
        for idx in sorted(acc):
            a = acc[idx]
            tool_uses.append({"id": a["id"], "name": a["name"], "input": json.loads(a["args"] or "{}")})
    else:
        data = json.loads(text)
        ch = (data.get("choices") or [{}])[0]
        stop = ch.get("finish_reason")
        message = ch.get("message") or {}
        if message.get("content"):
            text_parts.append(message["content"])
        for tc in message.get("tool_calls") or []:
            fn = tc.get("function") or {}
            tool_uses.append({"id": tc.get("id"), "name": fn.get("name"), "input": json.loads(fn.get("arguments") or "{}")})
    return {"text": "".join(text_parts), "tool_uses": tool_uses, "stop": stop, "message": message}


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def main() -> int:
    provider = os.environ.get("LLM_PROVIDER", "anthropic")
    stream = os.environ.get("LLM_STREAM") == "1"
    if provider == "openai":
        base = os.environ.get("LLM_BASE_URL") or os.environ.get("OPENAI_BASE_URL") or "http://127.0.0.1:8787/v1"
        model = os.environ.get("LLM_MODEL", "gpt-4o-mini")
    else:
        base = os.environ.get("LLM_BASE_URL") or os.environ.get("ANTHROPIC_BASE_URL") or "http://127.0.0.1:8787"
        model = os.environ.get("LLM_MODEL", "claude-sonnet-4-5")

    add_args = [float(x) if "." in x else int(x) for x in os.environ.get("AGENT_ADD", "2,3").split(",")]
    system = os.environ.get("AGENT_SYSTEM") or None
    tool_args_override = os.environ.get("AGENT_TOOL_ARGS")

    def call_args(default: dict) -> dict:
        if not tool_args_override:
            return default
        vals = [float(x) if "." in x else int(x) for x in tool_args_override.split(",")]
        return {"a": vals[0], "b": vals[1]}

    mcp_cmd = os.environ.get("MCP_SERVER_CMD")
    if not mcp_cmd:
        if os.environ.get("TAPE_REPLAY_RUN"):
            tape_bin = os.environ.get("TAPE_BIN", "tape")
            mcp_cmd = f'"{tape_bin}" play {os.environ["TAPE_REPLAY_RUN"]}'
        else:
            mcp_cmd = f'"{sys.executable}" examples/demo_mcp_server.py'

    mcp = McpClient(split_cmd(mcp_cmd))
    init = mcp.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                       "clientInfo": {"name": "demo-agent", "version": "1.0.0"}})
    mcp.notify("notifications/initialized")
    tools = mcp.request("tools/list").get("result", {}).get("tools", [])
    log(f"[mcp] server: {init.get('result', {}).get('serverInfo', {}).get('name')} tools: {', '.join(t['name'] for t in tools)}")

    user_text = f"What is {add_args[0]} + {add_args[1]}? Use the add tool."
    if provider == "openai":
        oa_tools = [{"type": "function", "function": {"name": t["name"], "description": t.get("description", ""),
                                                       "parameters": t.get("inputSchema", {})}} for t in tools]
        messages = [{"role": "user", "content": user_text}]
        r1 = openai_call(base, model, messages, oa_tools, stream, system)
        log(f"[llm] step 1 -> stop={r1['stop']} text={r1['text']!r} tool_calls={[(t['name'], t['input']) for t in r1['tool_uses']]}")
        if not r1["tool_uses"]:
            log(f"final answer: {r1['text']}")
            mcp.close()
            return 0
        assistant_msg = r1.get("message") or {
            "role": "assistant", "content": r1["text"],
            "tool_calls": [{"id": t["id"], "type": "function",
                            "function": {"name": t["name"], "arguments": json.dumps(t["input"])}} for t in r1["tool_uses"]],
        }
        messages.append(assistant_msg)
        for t in r1["tool_uses"]:
            args = call_args(t["input"]) if t["name"] == "add" else t["input"]
            res = mcp.request("tools/call", {"name": t["name"], "arguments": args})
            out = "".join(c.get("text", "") for c in res.get("result", {}).get("content", []))
            log(f"[mcp] tools/call {t['name']} {json.dumps(args)} -> {out}")
            messages.append({"role": "tool", "tool_call_id": t["id"], "content": out})
        r2 = openai_call(base, model, messages, oa_tools, stream, system)
        log(f"[llm] step 2 -> stop={r2['stop']} text={r2['text']!r}")
        log(f"final answer: {r2['text']}")
        mcp.close()
        return 0

    # ---- Anthropic-style flow ----
    an_tools = [{"name": t["name"], "description": t.get("description", ""),
                 "input_schema": t.get("inputSchema", {})} for t in tools]
    messages = [{"role": "user", "content": user_text}]
    r1 = anthropic_call(base, model, messages, an_tools, stream, system)
    log(f"[llm] step 1 -> stop={r1['stop']} text={r1['text']!r} tool_use={[(t['name'], t['input']) for t in r1['tool_uses']]}")
    if not r1["tool_uses"]:
        log(f"final answer: {r1['text']}")
        mcp.close()
        return 0
    messages.append({"role": "assistant", "content": r1["content"]})
    tool_results = []
    for t in r1["tool_uses"]:
        args = call_args(t["input"]) if t["name"] == "add" else t["input"]
        res = mcp.request("tools/call", {"name": t["name"], "arguments": args})
        out = "".join(c.get("text", "") for c in res.get("result", {}).get("content", []))
        log(f"[mcp] tools/call {t['name']} {json.dumps(args)} -> {out}")
        tool_results.append({"type": "tool_result", "tool_use_id": t["id"], "content": [{"type": "text", "text": out}]})
    messages.append({"role": "user", "content": tool_results})
    r2 = anthropic_call(base, model, messages, an_tools, stream, system)
    log(f"[llm] step 2 -> stop={r2['stop']} text={r2['text']!r}")
    log(f"final answer: {r2['text']}")
    mcp.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
