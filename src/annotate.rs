//! GitHub Actions integration: workflow-command annotations and the job
//! summary (`$GITHUB_STEP_SUMMARY`).
//!
//! Annotation lines look like:
//!
//! ```text
//! ::error title=tape · 第 4 步 tool call 参数变了::search: 参数变化字段: query%0AA: {"query":"price"}%0AB: {"query":"pricing"}
//! ```
//!
//! Escaping follows the Actions runner rules: `%` → `%25`, `\r` → `%0D`,
//! `\n` → `%0A` in the message; property values additionally escape `:` and `,`.

use crate::diff::{step_phrase, DiffReport};
use std::io::Write;

pub fn escape_data(s: &str) -> String {
    sreplace(s)
}

fn sreplace(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

pub fn escape_property(s: &str) -> String {
    sreplace(s).replace(':', "%3A").replace(',', "%2C")
}

/// One `::error` annotation line.
pub fn annotation(level: &str, title: &str, message: &str) -> String {
    format!(
        "::{level} title={}::{}",
        escape_property(title),
        escape_data(message)
    )
}

pub fn in_github_actions() -> bool {
    std::env::var("GITHUB_ACTIONS")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// All annotation lines for a diff report.
pub fn annotations_for(report: &DiffReport) -> Vec<String> {
    let mut out = Vec::new();
    for d in &report.drifts {
        let title = format!("tape · {}", step_phrase(d.step, &d.title));
        let mut msg = d.detail.clone();
        if let Some(a) = &d.a {
            msg.push_str(&format!("\nA: {a}"));
        }
        if let Some(b) = &d.b {
            msg.push_str(&format!("\nB: {b}"));
        }
        out.push(annotation("error", &title, &msg));
    }
    out
}

fn md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// Markdown for `$GITHUB_STEP_SUMMARY`.
pub fn step_summary_markdown(
    report: &DiffReport,
    baseline_label: &str,
    observed_label: &str,
) -> String {
    let mut md = String::new();
    if report.same() {
        md.push_str(&format!(
            "### 📼 tape ci — ✅ no drift\n\n`{}` vs `{}` — {} steps, identical.\n",
            baseline_label, observed_label, report.a_steps
        ));
        return md;
    }
    md.push_str(&format!(
        "### 📼 tape ci — ❌ {}\n\n**{}**\n\n| step | layer | drift | detail |\n| --- | --- | --- | --- |\n",
        report.summary(),
        report.summary()
    ));
    for d in &report.drifts {
        md.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            d.step,
            d.layer,
            md_cell(&d.title),
            md_cell(&d.detail)
        ));
    }
    md.push_str("\n<details><summary>drift details (A = baseline, B = current)</summary>\n\n");
    for d in &report.drifts {
        md.push_str(&format!(
            "**{}** — {}\n\n",
            step_phrase(d.step, &d.title),
            d.detail
        ));
        if let Some(a) = &d.a {
            md.push_str(&format!("- A: `{}`\n", a.replace('`', "'")));
        }
        if let Some(b) = &d.b {
            md.push_str(&format!("- B: `{}`\n", b.replace('`', "'")));
        }
        md.push('\n');
    }
    md.push_str("</details>\n");
    md
}

/// Append markdown to `$GITHUB_STEP_SUMMARY` when running in Actions.
pub fn append_step_summary(markdown: &str) -> bool {
    let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") else {
        return false;
    };
    if path.trim().is_empty() {
        return false;
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut f) => {
            let _ = writeln!(f, "{markdown}");
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::Drift;

    #[test]
    fn escaping_follows_actions_rules() {
        assert_eq!(escape_data("100% done"), "100%25 done");
        assert_eq!(escape_data("a\r\nb"), "a%0D%0Ab");
        assert_eq!(escape_property("a:b,c"), "a%3Ab%2Cc");
    }

    #[test]
    fn annotation_line_shape() {
        let line = annotation("error", "tape · 第 4 步 tool call 参数变了", "x\ny");
        assert_eq!(
            line,
            "::error title=tape · 第 4 步 tool call 参数变了::x%0Ay"
        );
    }

    #[test]
    fn annotations_for_report_escape_multiline_messages() {
        let report = DiffReport {
            a_name: "a".into(),
            b_name: "b".into(),
            a_steps: 9,
            b_steps: 9,
            a_breakdown: "x".into(),
            b_breakdown: "x".into(),
            drifts: vec![Drift {
                step: 4,
                layer: "mcp".into(),
                code: "tool_call_args".into(),
                structural: false,
                title: "tool call 参数变了".into(),
                detail: "search: 参数变化字段: query".into(),
                a: Some("{\"query\":\"price\"}".into()),
                b: Some("{\"query\":\"pricing\"}".into()),
                context: vec![],
            }],
        };
        let lines = annotations_for(&report);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(
            "::error title=tape · 第 4 步 tool call 参数变了::search: 参数变化字段: query%0AA: "
        ));
        assert!(lines[0].contains("%0AB: "));
        let md = step_summary_markdown(&report, "a", "b");
        assert!(md.contains("第 4 步 tool call 参数变了"));
        assert!(md.contains("| 4 | mcp | tool call 参数变了 |"));
    }
}
