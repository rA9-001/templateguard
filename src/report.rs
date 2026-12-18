use crate::impact::{PipelineResult, Report, Status};
use std::fmt::Write;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Format {
    /// Human-readable terminal output
    Text,
    /// Markdown, for PR comments or pipeline summaries
    Markdown,
    /// Azure DevOps logging commands (pipeline errors/warnings)
    Azure,
    /// Machine-readable JSON
    Json,
}

/// Longest diff shown per pipeline in text/markdown output.
const MAX_DIFF_LINES: usize = 60;

pub fn render(r: &Report, format: Format) -> String {
    match format {
        Format::Text => text(r),
        Format::Markdown => markdown(r),
        Format::Azure => azure(r),
        Format::Json => serde_json::to_string_pretty(r).expect("report serializes") + "\n",
    }
}

fn headline(r: &Report) -> String {
    format!("Template change in {}: {} → {}", r.template_repo, r.changed_ref, r.base_ref)
}

fn scope_line(r: &Report) -> String {
    format!(
        "Scanned {} YAML pipeline(s) in {} project(s): {} use this template repository",
        r.yaml_pipelines, r.projects_scanned, r.consumers
    )
}

fn counts_line(r: &Report) -> String {
    [Status::Breaks, Status::Changed, Status::Fixed, Status::AlreadyBroken, Status::Unavailable, Status::Pinned, Status::Unchanged]
        .iter()
        .map(|s| format!("{} {}", r.count(*s), s.phrase()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncated_diff(diff: &str) -> String {
    let lines: Vec<&str> = diff.lines().collect();
    let mut out = lines.iter().take(MAX_DIFF_LINES).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > MAX_DIFF_LINES {
        let _ = write!(out, "\n... {} more line(s)", lines.len() - MAX_DIFF_LINES);
    }
    out
}

fn title(p: &PipelineResult) -> String {
    format!("{}/{} (#{})", p.project, p.name, p.id)
}

fn text(r: &Report) -> String {
    let mut out = format!("{}\n{}\n{}\n\n", headline(r), scope_line(r), counts_line(r));
    let (unchanged, shown): (Vec<_>, Vec<_>) = r.results.iter().partition(|p| p.status == Status::Unchanged);
    for p in shown {
        let size = if p.status == Status::Changed { format!("  +{} -{} lines", p.added, p.removed) } else { String::new() };
        let _ = writeln!(out, "{:<10} {}{size}", p.status.label(), title(p));
        if let Some(d) = &p.detail {
            let _ = writeln!(out, "           {d}");
        }
        if let Some(diff) = &p.diff {
            for line in truncated_diff(diff).lines() {
                let _ = writeln!(out, "           {line}");
            }
        }
        out.push('\n');
    }
    if !unchanged.is_empty() {
        let names: Vec<_> = unchanged.iter().map(|p| title(p)).collect();
        let _ = writeln!(out, "UNCHANGED  {}", names.join(", "));
    }
    for n in &r.notes {
        let _ = writeln!(out, "note: {n}");
    }
    if r.consumers == 0 {
        out.push_str("No pipeline uses this template repository.\n");
    }
    out
}

fn markdown(r: &Report) -> String {
    let mut out = format!("### templateguard — {}\n\n{}\n\n**{}**\n\n", headline(r), scope_line(r), counts_line(r));
    let shown: Vec<_> = r.results.iter().filter(|p| p.status != Status::Unchanged).collect();
    if shown.is_empty() {
        out.push_str(if r.consumers == 0 {
            "No pipeline uses this template repository.\n"
        } else {
            "✅ No pipeline changes: every pipeline using these templates compiles to the same result.\n"
        });
    } else {
        out.push_str("| Result | Pipeline | Details |\n|---|---|---|\n");
        for p in &shown {
            let icon = match p.status {
                Status::Breaks => "🔴",
                Status::Changed => "🟡",
                Status::Fixed => "🟢",
                Status::AlreadyBroken | Status::Unavailable => "⚪",
                _ => "🔵",
            };
            let detail = match (p.status, &p.detail) {
                (Status::Changed, _) => format!("+{} -{} lines", p.added, p.removed),
                (_, Some(d)) => d.replace('|', "\\|").replace('\n', " "),
                _ => String::new(),
            };
            let _ = writeln!(out, "| {icon} {} | [{}]({}) | {detail} |", p.status.label(), title(p), p.url);
        }
        for p in shown.iter().filter(|p| p.diff.is_some()) {
            let _ = write!(out, "\n**{}**\n\n```diff\n{}\n```\n", title(p), truncated_diff(p.diff.as_deref().unwrap_or_default()));
        }
    }
    for n in &r.notes {
        let _ = writeln!(out, "\n_note: {n}_");
    }
    out
}

fn azure_escape(s: &str) -> String {
    s.replace('%', "%AZP25").replace('\r', "%0D").replace('\n', "%0A")
}

fn azure(r: &Report) -> String {
    let mut out = String::new();
    for p in &r.results {
        let level = match p.status {
            Status::Breaks => "error",
            Status::AlreadyBroken | Status::Unavailable => "warning",
            _ => continue,
        };
        let detail = p.detail.as_deref().unwrap_or_default();
        let _ = writeln!(out, "##vso[task.logissue type={level}]{}", azure_escape(&format!("{} {}: {detail}", p.status.label(), title(p))));
    }
    out.push_str(&text(r));
    out
}
