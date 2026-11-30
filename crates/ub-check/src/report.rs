use crate::model::{CheckDirection, CheckReport, RunMode};

pub fn format_text(report: &CheckReport) -> String {
    if report.findings.is_empty() {
        return "No issues found.\n".to_string();
    }
    let mut lines = Vec::new();
    for dir in CheckDirection::ALL {
        let dir_findings: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.direction == dir)
            .collect();
        if dir_findings.is_empty() {
            continue;
        }
        lines.push(format!("=== {} ({}) ===", dir.as_str(), dir_findings.len()));
        for f in dir_findings {
            lines.push(format!(
                "{}:{} [{}] {}: {}",
                f.file,
                f.line,
                f.severity.as_str(),
                f.rule,
                f.message
            ));
            if !f.related.is_empty() {
                let preview = if f.related.len() > 8 {
                    let head = f.related[..8].join(", ");
                    format!("{head}, +{} more", f.related.len() - 8)
                } else {
                    f.related.join(", ")
                };
                lines.push(format!("  related: {preview}"));
            }
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

pub fn format_json(report: &CheckReport) -> String {
    let mut json = serde_json::to_string_pretty(report).expect("serialize ub-check JSON report");
    json.push('\n');
    json
}

fn dir_verdict_part(report: &CheckReport, dir: CheckDirection) -> String {
    let key = dir.as_str();
    match report.summary.by_direction.get(key) {
        Some(ds) if ds.ran => format!("{key}={}/{}", ds.errors, ds.warnings),
        Some(ds) if ds.skipped_reason.is_some() => format!("{key}=skipped"),
        _ => format!("{key}=off"),
    }
}

pub fn format_stderr_verdict(report: &CheckReport, exit_code: i32) -> String {
    let mode_label = match &report.mode {
        RunMode::Incremental { .. } => "incremental",
        RunMode::Full => "full",
    };
    let parts = [
        dir_verdict_part(report, CheckDirection::Guard),
        dir_verdict_part(report, CheckDirection::Deps),
        dir_verdict_part(report, CheckDirection::Contract),
    ]
    .join(" ");
    let errs = report.summary.total_errors;
    let warns = report.summary.total_warnings;
    let ms = report.summary.elapsed_ms;

    if exit_code != 0 || !report.summary.passed {
        format!(
            "[ub-check] FAIL (exit {exit_code}): mode={mode_label} errors={errs} warnings={warns} ({parts}, elapsed={ms}ms)."
        )
    } else if warns > 0 {
        format!(
            "[ub-check] WARN (exit 0): mode={mode_label} errors=0 warnings={warns} ({parts}, elapsed={ms}ms). Review warnings or pass --strict to fail."
        )
    } else {
        format!(
            "[ub-check] PASS (exit 0): mode={mode_label} errors=0 warnings=0 ({parts}, elapsed={ms}ms)."
        )
    }
}
