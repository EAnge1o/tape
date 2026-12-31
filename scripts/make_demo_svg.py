#!/usr/bin/env python3
"""Render docs/demo.svg from REAL `tape` command output.

    python scripts/make_demo_svg.py

What it does (in a throwaway temp dir, using the example fixtures):
  1. REC   — runs examples/demo_agent.py with the MCP server launched through
             `tape rec` (HTTP proxy + MCP stdio proxy in one process) against
             examples/mock_llm_server.py.
  2. REPORT— `tape report demo-live` (the cross-layer timeline).
  3. CI    — `AGENT_TOOL_ARGS=2,4 tape ci demo-live --github -- python examples/demo_agent.py`
             (drifted tool-call args -> annotations + summary).

The captured lines are then laid out as three terminal panels. Nothing is
staged: every body line below comes straight from the subprocess output.
"""
from __future__ import annotations

import html
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXAMPLES = ROOT / "examples"
TAIL = ROOT / "target" / "release" / "tape"
if not TAIL.exists():
    TAIL = ROOT / "target" / "debug" / "tape"
if os.name == "nt":
    TAIL = TAIL.with_suffix(".exe")
OUT = ROOT / "docs" / "demo.svg"

PROXY_PORT = 8787
MOCK_PORT = 9999

MONO = "'JetBrains Mono','Cascadia Code','SF Mono',Consolas,ui-monospace,monospace"
CJK = "'Microsoft YaHei','PingFang SC','Noto Sans CJK SC',sans-serif"

COL = {
    "text": "#c9d1d9",
    "dim": "#8b949e",
    "amber": "#f5b83d",
    "violet": "#b69cff",
    "blue": "#79c0ff",
    "red": "#ff8a7a",
    "green": "#7ee787",
    "bg": "#0d1117",
    "panel": "#0f141c",
    "line": "#232b36",
}


def wait_port(port: int, timeout: float = 15.0) -> None:
    end = time.time() + timeout
    while time.time() < end:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.3):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {port} did not open")


def merge_out(out: str, err: str) -> list[str]:
    """We capture stdout+stderr as one stream (stderr=STDOUT), so just split."""
    return [ln.rstrip("\r") for ln in out.splitlines() if ln.strip()]


def run(cmd: list[str], cwd: Path, env: dict | None = None) -> list[str]:
    full = os.environ.copy()
    if env:
        full.update(env)
    proc = subprocess.run(cmd, cwd=str(cwd), env=full, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace",
                          timeout=180)
    if proc.returncode not in (0, 1):
        raise RuntimeError(f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stdout}")
    return merge_out(proc.stdout, "")


def collect(tape: str, py: str, work: Path) -> list[tuple[str, list[str]]]:
    mock = subprocess.Popen(
        [py, str(EXAMPLES / "mock_llm_server.py"), str(MOCK_PORT), "2"],
        cwd=str(work), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    wait_port(MOCK_PORT)
    rec_cmd = (f'"{tape}" rec --name demo-live --listen 127.0.0.1:{PROXY_PORT} '
               f'--upstream http://127.0.0.1:{MOCK_PORT} -- "{py}" "{EXAMPLES / "demo_mcp_server.py"}"')
    rec_lines_all = run(
        [py, str(EXAMPLES / "demo_agent.py")],
        work,
        env={"MCP_SERVER_CMD": rec_cmd, "LLM_BASE_URL": f"http://127.0.0.1:{PROXY_PORT}"},
    )
    mock.wait(timeout=30)

    # Panel 1: keep the lines that tell the tape story (proxy banner, rec #N, tool call, final, recorded)
    rec_lines = []
    for ln in rec_lines_all:
        if ln.startswith(("tape: recording", "[mcp] server", "[mcp] tools/call", "final answer")):
            rec_lines.append(ln)
        elif ln.startswith("tape: rec #"):
            rec_lines.append(ln)
        elif ln.startswith("[recorded"):
            rec_lines.append(ln)

    report = run([tape, "report", "demo-live"], work)

    ci_all = run(
        [tape, "ci", "demo-live", "--github", "--", py, str(EXAMPLES / "demo_agent.py")],
        work,
        env={"AGENT_TOOL_ARGS": "2,4"},
    )
    ci_lines = [ln for ln in ci_all
                if ln.startswith(("summary:", "step ", "  A:", "  B:", "exit:", "::error"))]

    def tidy(ln: str) -> str:
        # cosmetic only: show portable paths instead of this machine's absolute ones
        ln = ln.replace(str(EXAMPLES / "demo_mcp_server.py"), "examples/demo_mcp_server.py")
        ln = ln.replace(str(EXAMPLES / "demo_agent.py"), "examples/demo_agent.py")
        ln = ln.replace(py, "python")
        ln = ln.replace(".tape/runs\\", ".tape/runs/")
        return ln

    return [
        ("REC  ·  tape rec — one trace, three layers", [tidy(x) for x in rec_lines]),
        ("REPORT  ·  tape report demo-live — the cross-layer timeline", [tidy(x) for x in report]),
        ("CI  ·  AGENT_TOOL_ARGS=2,4 tape ci demo-live --github -- python examples/demo_agent.py", [tidy(x) for x in ci_lines]),
    ]


def classify(line: str) -> tuple[str, str]:
    """(color, weight) for one output line."""
    if line.startswith("::error"):
        return COL["red"], "400"
    if line.startswith("summary:") or line.startswith("[recorded") or line.startswith("[replayed"):
        return COL["amber"], "700"
    if line.startswith("exit:"):
        return COL["red"], "400"
    if line.startswith("tape: recording"):
        return COL["dim"], "400"
    if line.startswith("tape: rec #"):
        # color the layer tag
        return COL["text"], "400"
    if line.startswith("[mcp]") or " mcp " in line or "  mcp  " in line:
        return COL["violet"], "400"
    if " llm " in line or "  llm  " in line:
        return COL["amber"], "400"
    if line.startswith("step "):
        return COL["text"], "700"
    return COL["text"], "400"


def esc(s: str) -> str:
    return html.escape(s, quote=False)


def render(panels: list[tuple[str, list[str]]]) -> str:
    W = 1180
    pad_x = 28
    top = 34
    char_w = 7.82  # 13px JetBrains Mono
    max_chars = int((W - 2 * pad_x - 24) / char_w)  # usable inside a panel

    blocks = []
    y = top
    for title, lines in panels:
        wrapped: list[str] = []
        for ln in lines:
            if len(ln) > max_chars:
                ln = ln[: max_chars - 1] + "…"
            wrapped.append(ln)
        body_h = 18 + len(wrapped) * 22 + 14
        h = 34 + body_h
        panel = []
        panel.append(f'<rect x="0" y="{y}" width="{W}" height="{h}" rx="14" fill="{COL["panel"]}" stroke="{COL["line"]}" stroke-width="1.5"/>')
        # title bar
        panel.append(f'<circle cx="24" cy="{y + 19}" r="5.5" fill="#ff5f57"/>'
                     f'<circle cx="43" cy="{y + 19}" r="5.5" fill="#febc2e"/>'
                     f'<circle cx="62" cy="{y + 19}" r="5.5" fill="#28c840"/>')
        panel.append(f'<text x="84" y="{y + 24}" font-family="{MONO}" font-size="13" fill="{COL["dim"]}">{esc(title)}</text>')
        panel.append(f'<line x1="0" y1="{y + 36}" x2="{W}" y2="{y + 36}" stroke="{COL["line"]}" stroke-width="1"/>')
        ty = y + 36 + 10
        for ln in wrapped:
            ty += 22
            color, weight = classify(ln)
            family = CJK if any(ord(c) > 0x2E80 for c in ln) else MONO
            panel.append(
                f'<text x="{pad_x}" y="{ty}" font-family="{family}" font-size="13" font-weight="{weight}" '
                f'fill="{color}" xml:space="preserve">{esc(ln)}</text>'
            )
        blocks.append("\n    ".join(panel))
        y += h + 22

    total_h = y + 44
    footer = (f'<text x="{W // 2}" y="{total_h - 16}" text-anchor="middle" font-family="{MONO}" '
              f'font-size="11.5" fill="#5b6470">rendered from real command output by scripts/make_demo_svg.py — not staged</text>')
    return f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{total_h}" viewBox="0 0 {W} {total_h}" role="img" aria-label="tape demo: rec, report and tape ci, rendered from real command output">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#10141c"/>
      <stop offset="1" stop-color="#0a0d12"/>
    </linearGradient>
  </defs>
  <rect width="{W}" height="{total_h}" rx="18" fill="url(#bg)"/>
  {chr(10).join("    " + b for b in blocks)}
  {footer}
</svg>
'''


def main() -> int:
    py = sys.executable
    work = Path(tempfile.mkdtemp(prefix="tape-demo-"))
    try:
        panels = collect(str(TAIL), py, work)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    svg = render(panels)
    OUT.write_text(svg, encoding="utf-8", newline="\n")
    print(f"wrote {OUT} ({len(svg)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
