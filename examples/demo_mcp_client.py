#!/usr/bin/env python3
"""A scripted MCP stdio client for `tape` demos and tests.

    python examples/demo_mcp_client.py -- tape rec --name demo -- python examples/demo_mcp_server.py
    python examples/demo_mcp_client.py -- tape play demo

Runs the same scripted session in every mode (initialize -> tools/list ->
tools/call echo -> tools/call add) and prints one line per result, so record
and replay output can be compared by eye or by CI. Exits with the server
command's exit code.
"""
from __future__ import annotations

import json
import subprocess
import sys


def main() -> int:
    args = sys.argv[1:]
    if args and args[0] == "--":
        args = args[1:]
    if not args:
        print("usage: demo_mcp_client.py -- <command...>", file=sys.stderr)
        return 2

    proc = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            text=True, encoding="utf-8")
    next_id = 0

    def request(method: str, params: dict | None = None) -> dict:
        nonlocal next_id
        next_id += 1
        proc.stdin.write(json.dumps({
            "jsonrpc": "2.0", "id": next_id, "method": method, "params": params or {},
        }) + "\n")
        proc.stdin.flush()
        while True:  # notifications carry no id -- skip them
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError(f"server closed during {method}")
            msg = json.loads(line)
            if msg.get("id") == next_id:
                return msg

    def notify(method: str, params: dict | None = None) -> None:
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method,
                                     "params": params or {}}) + "\n")
        proc.stdin.flush()

    def result_text(reply: dict) -> str:
        if "error" in reply:
            return f"<error {reply['error'].get('code')}: {reply['error'].get('message')}>"
        return "".join(c.get("text", "") for c in reply.get("result", {}).get("content", []))

    init = request("initialize", {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "demo-client", "version": "1.0.0"},
    })
    print("server:", init.get("result", {}).get("serverInfo", {}).get("name"))
    notify("notifications/initialized")

    tools = request("tools/list")
    print("tools:", ", ".join(t["name"] for t in tools.get("result", {}).get("tools", [])))

    echo = request("tools/call", {"name": "echo", "arguments": {"text": "hello from mcp"}})
    print("echo:", result_text(echo))

    add = request("tools/call", {"name": "add", "arguments": {"a": 2, "b": 3}})
    print("add(2, 3):", result_text(add))

    try:
        proc.stdin.close()
    except OSError:
        pass
    try:
        return proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
