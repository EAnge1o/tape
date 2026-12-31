# Changelog

## 0.1.0 — 2026-12-31

First release: one Rust binary, three layers, one timeline.

- `tape rec` — MCP stdio proxy and HTTP reverse proxy, separately or together
  in one unified trace (`.tape/runs/<stamp>-<name>/`, schema v2).
- `tape play` — offline MCP stdio replay and HTTP/LLM replay server.
- `tape diff` — per-layer diff (LLM positional, MCP content-based, HTTP by
  interaction key), exit codes 0 / 1 / 2.
- `tape ci` — replay a baseline while running the current agent, capture the
  observed trace, emit GitHub annotations (`第 4 步 tool call 参数变了；
  第 7 步最终答案漂移`), job summary and `--json`.
- Reads legacy tapedeck, mcptape and mocktape YAML cassettes transparently.
- `tape ls`, `tape report` (cross-layer timeline).
