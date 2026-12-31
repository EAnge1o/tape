#!/usr/bin/env python3
"""Deterministic mock LLM + REST upstream for `tape` demos and tests.

    python examples/mock_llm_server.py 9999

Endpoints
  POST /v1/messages           Anthropic-style messages API (JSON or SSE stream)
  POST /v1/chat/completions   OpenAI-style chat completions (JSON or SSE stream)
  GET  /users                 plain JSON REST endpoint (generic HTTP layer)

Set MOCK_LLM_DRIFT=1 to change the final answer (simulates a model / server
change between two recordings). No dependencies — just the stdlib.
"""
from __future__ import annotations

import json
import os
import socketserver
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DRIFT = os.environ.get("MOCK_LLM_DRIFT") == "1"


def sse(events: list[tuple[str, dict]]) -> bytes:
    out = []
    for name, payload in events:
        out.append(f"event: {name}\ndata: {json.dumps(payload, ensure_ascii=False)}\n\n")
    return "".join(out).encode("utf-8")


def tool_result_text(messages: list) -> str | None:
    for m in messages:
        if m.get("role") == "user" and isinstance(m.get("content"), list):
            for c in m["content"]:
                if isinstance(c, dict) and c.get("type") == "tool_result":
                    rc = c.get("content")
                    if isinstance(rc, str):
                        return rc
                    if isinstance(rc, list):
                        return " ".join(x.get("text", "") for x in rc if isinstance(x, dict))
    return None


def add_tool_from(body: dict) -> dict | None:
    tools = body.get("tools") or []
    for t in tools:
        name = t.get("name") or (t.get("function") or {}).get("name")
        if name == "add":
            return t
    return None


# ---------------------------------------------------------------------------
# Anthropic /v1/messages
# ---------------------------------------------------------------------------

def anthropic_plan(body: dict):
    """Return (blocks, stop_reason) where blocks are Anthropic content blocks."""
    messages = body.get("messages") or []
    result_text = tool_result_text(messages)
    if result_text is not None:
        text = f"The answer is {result_text}." if not DRIFT else f"The answer is {result_text}, give or take one."
        return [{"type": "text", "text": text}], "end_turn"
    if add_tool_from(body) is not None and body.get("tool_choice") != {"type": "none"}:
        return [
            {"type": "text", "text": "I'll add them with the add tool."},
            {"type": "tool_use", "id": "toolu_mock_1", "name": "add", "input": {"a": 2, "b": 3}},
        ], "tool_use"
    return [{"type": "text", "text": "No tool needed."}], "end_turn"


def anthropic_json(body: dict) -> dict:
    blocks, stop = anthropic_plan(body)
    return {
        "id": "msg_mock_0001",
        "type": "message",
        "role": "assistant",
        "model": body.get("model", "mock-claude"),
        "content": blocks,
        "stop_reason": stop,
        "stop_sequence": None,
        "usage": {"input_tokens": 42, "output_tokens": 17},
    }


def anthropic_sse(body: dict) -> bytes:
    blocks, stop = anthropic_plan(body)
    model = body.get("model", "mock-claude")
    events: list[tuple[str, dict]] = [
        ("message_start", {"type": "message_start", "message": {
            "id": "msg_mock_0001", "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 42, "output_tokens": 1}}}),
    ]
    for idx, block in enumerate(blocks):
        if block["type"] == "text":
            events.append(("content_block_start", {"type": "content_block_start", "index": idx,
                                                    "content_block": {"type": "text", "text": ""}}))
            text = block["text"]
            mid = max(1, len(text) // 2)
            for piece in (text[:mid], text[mid:]):
                if piece:
                    events.append(("content_block_delta", {"type": "content_block_delta", "index": idx,
                                                           "delta": {"type": "text_delta", "text": piece}}))
            events.append(("content_block_stop", {"type": "content_block_stop", "index": idx}))
        else:  # tool_use
            events.append(("content_block_start", {"type": "content_block_start", "index": idx,
                                                    "content_block": {"type": "tool_use", "id": block["id"],
                                                                      "name": block["name"], "input": {}}}))
            partial = json.dumps(block["input"])
            half = max(1, len(partial) // 2)
            for piece in (partial[:half], partial[half:]):
                if piece:
                    events.append(("content_block_delta", {"type": "content_block_delta", "index": idx,
                                                           "delta": {"type": "input_json_delta", "partial_json": piece}}))
            events.append(("content_block_stop", {"type": "content_block_stop", "index": idx}))
    events.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop},
                                     "usage": {"output_tokens": 17}}))
    events.append(("message_stop", {"type": "message_stop"}))
    return sse(events)


# ---------------------------------------------------------------------------
# OpenAI /v1/chat/completions
# ---------------------------------------------------------------------------

def openai_plan(body: dict):
    """Return (message_dict, finish_reason)."""
    messages = body.get("messages") or []
    for m in messages:
        if m.get("role") == "tool":
            text = f"The answer is {m.get('content')}." if not DRIFT else f"The answer is {m.get('content')}, give or take one."
            return {"role": "assistant", "content": text}, "stop"
    if add_tool_from(body) is not None:
        return {
            "role": "assistant",
            "content": "I'll add them with the add tool.",
            "tool_calls": [{
                "id": "call_mock_1", "type": "function",
                "function": {"name": "add", "arguments": json.dumps({"a": 2, "b": 3})},
            }],
        }, "tool_calls"
    return {"role": "assistant", "content": "No tool needed."}, "stop"


def openai_json(body: dict) -> dict:
    message, finish = openai_plan(body)
    return {
        "id": "chatcmpl-mock-1",
        "object": "chat.completion",
        "created": 1700000000,
        "model": body.get("model", "mock-gpt"),
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 40, "completion_tokens": 18, "total_tokens": 58},
    }


def openai_sse(body: dict) -> bytes:
    message, finish = openai_plan(body)
    model = body.get("model", "mock-gpt")
    chunks = []

    def chunk(delta: dict, finish_reason=None) -> dict:
        return {
            "id": "chatcmpl-mock-1", "object": "chat.completion.chunk", "created": 1700000000,
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }

    chunks.append(chunk({"role": "assistant", "content": ""}))
    if message.get("content"):
        text = message["content"]
        mid = max(1, len(text) // 2)
        for piece in (text[:mid], text[mid:]):
            if piece:
                chunks.append(chunk({"content": piece}))
    for i, tc in enumerate(message.get("tool_calls") or []):
        args = tc["function"]["arguments"]
        chunks.append(chunk({"tool_calls": [{"index": i, "id": tc["id"], "type": "function",
                                              "function": {"name": tc["function"]["name"], "arguments": ""}}]}))
        chunks.append(chunk({"tool_calls": [{"index": i, "function": {"arguments": args}}]}))
    chunks.append(chunk({}, finish))
    chunks.append({
        "id": "chatcmpl-mock-1", "object": "chat.completion.chunk", "created": 1700000000, "model": model,
        "choices": [], "usage": {"prompt_tokens": 40, "completion_tokens": 18, "total_tokens": 58},
    })
    out = []
    for c in chunks:
        out.append(f"data: {json.dumps(c)}\n\n")
    out.append("data: [DONE]\n\n")
    return "".join(out).encode("utf-8")


# ---------------------------------------------------------------------------
# HTTP plumbing
# ---------------------------------------------------------------------------

class MockServer(ThreadingHTTPServer):
    daemon_threads = True

    def server_bind(self):
        # HTTPServer.server_bind() calls socket.getfqdn(), which can stall for
        # many seconds on some CI runners (notably macOS). 127.0.0.1 needs no lookup.
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = host
        self.server_port = port


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep stdio clean
        pass

    def _send(self, status: int, content_type: str, raw: bytes) -> None:
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(raw)))
        self.send_header("x-mock-server", "mock-llm")
        self.end_headers()
        self.wfile.write(raw)
        self.wfile.flush()
        srv = self.server
        srv.count = getattr(srv, "count", 0) + 1
        limit = getattr(srv, "max_requests", 0)
        if limit and srv.count >= limit:
            threading.Thread(target=srv.shutdown, daemon=True).start()

    def do_GET(self):
        if self.path.split("?")[0] == "/users":
            raw = json.dumps({"users": [{"id": 1, "name": "Ada"}, {"id": 2, "name": "Grace"}]}).encode()
            self._send(200, "application/json", raw)
        else:
            self._send(404, "application/json", b'{"error":"not found"}')

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw.decode("utf-8")) if raw else {}
        except ValueError:
            self._send(400, "application/json", b'{"error":"bad json"}')
            return
        path = self.path.split("?")[0]
        stream = bool(body.get("stream"))
        if path.endswith("/messages"):
            if stream:
                self._send(200, "text/event-stream", anthropic_sse(body))
            else:
                self._send(200, "application/json", json.dumps(anthropic_json(body)).encode())
        elif path.endswith("/chat/completions"):
            if stream:
                self._send(200, "text/event-stream", openai_sse(body))
            else:
                self._send(200, "application/json", json.dumps(openai_json(body)).encode())
        else:
            self._send(404, "application/json", b'{"error":"not found"}')


def main() -> int:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 9999
    max_requests = int(sys.argv[2]) if len(sys.argv) > 2 else 0
    server = MockServer(("127.0.0.1", port), Handler)
    server.max_requests = max_requests  # 0 = serve forever
    server.count = 0
    print(f"mock-llm listening on http://127.0.0.1:{port} (drift={DRIFT}, max_requests={max_requests})", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
