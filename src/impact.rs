//! Finds every pipeline that uses the template repository, compiles it twice with
//! Azure DevOps' own preview (once with the base branch, once with the change)
//! and classifies the difference.

use crate::ado::{enc, AzureDevOps, PipelineDef, Preview};
use crate::yaml::{self, Tracking};
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use std::collections::BTreeMap;

/// The template change under review.
#[derive(Debug, Clone)]
pub struct Target {
    pub project: String,
    pub repo: String,
    pub base_ref: String,
    pub changed_ref: String,
}

#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Projects to scan; empty means every project in the organization.
    pub projects: Vec<String>,
    /// Concurrent requests to Azure DevOps.
    pub parallel: usize,
}

/// Ordered from most to least important, which is also the report order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Compiles today, fails with the change.
    Breaks,
    /// Compiles both ways, but the final pipeline is different.
    Changed,
    /// Fails today, compiles with the change.
    Fixed,
    /// Fails both ways (not caused by this change).
    AlreadyBroken,
    /// Could not be checked (access, network, unreadable YAML).
    Unavailable,
    /// Uses the template repository at a pinned ref, so the merge does not affect it.
    Pinned,
    /// Identical final pipeline.
    Unchanged,
}

impl Status {
    /// Plural phrase for summary counts.
    pub fn phrase(self) -> &'static str {
        match self {
            Status::Breaks => "break",
            Status::Changed => "changed",
            Status::Fixed => "fixed",
            Status::AlreadyBroken => "already broken",
            Status::Unavailable => "could not be checked",
            Status::Pinned => "pinned",
            Status::Unchanged => "unchanged",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Status::Breaks => "BREAKS",
            Status::Changed => "CHANGED",
            Status::Fixed => "FIXED",
            Status::AlreadyBroken => "BROKEN",
            Status::Unavailable => "UNKNOWN",
            Status::Pinned => "PINNED",
            Status::Unchanged => "UNCHANGED",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineResult {
    pub project: String,
    pub id: u64,
    pub name: String,
    pub url: String,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub added: usize,
    pub removed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub org: String,
    pub template_repo: String,
    pub base_ref: String,
    pub changed_ref: String,
    pub projects_scanned: usize,
    pub yaml_pipelines: usize,
    pub consumers: usize,
    pub results: Vec<PipelineResult>,
    /// Problems that did not stop the review (unreadable projects, skipped pipelines).
    pub notes: Vec<String>,
}

impl Report {
    pub fn count(&self, s: Status) -> usize {
        self.results.iter().filter(|r| r.status == s).count()
    }
}

/// How a pipeline relates to the template repository.
enum Usage {
    NotUsed,
    /// The pipeline's own YAML lives in the template repository.
    OwnRepo,
    Uses { aliases: Vec<String>, notes: Vec<String> },
    Pinned(Vec<String>),
    Unreadable(String),
    /// Root YAML outside Azure Repos (not supported yet).
    OtherHost,
}

/// One pipeline to compile twice: refs for the base and for the change.
struct PreviewJob<'a> {
    def: &'a PipelineDef,
    base: BTreeMap<String, String>,
    changed: BTreeMap<String, String>,
    notes: Vec<String>,
}

/// Runs `f` over `items` with at most `n` calls in flight, preserving order.
pub fn par_map<T: Sync, R: Send>(items: &[T], n: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let f = &f;
    std::thread::scope(|s| {
        items
            .chunks(n.max(1))
            .flat_map(|chunk| {
                let handles: Vec<_> = chunk.iter().map(|item| s.spawn(move || f(item))).collect();
                handles.into_iter().map(|h| h.join().expect("worker thread panicked")).collect::<Vec<_>>()
            })
            .collect()
    })
}

fn usage(ado: &dyn AzureDevOps, def: &PipelineDef, t: &Target) -> Usage {
    if !def.repo_type.eq_ignore_ascii_case("TfsGit") {
        return Usage::OtherHost;
    }
    if def.project.eq_ignore_ascii_case(&t.project) && def.repo_name.eq_ignore_ascii_case(&t.repo) {
        return Usage::OwnRepo;
    }
    let text = match ado.file(&def.project, &def.repo_id, &def.yaml_path, &def.default_branch) {
        Ok(text) => text,
        Err(e) => return Usage::Unreadable(format!("could not read {}: {e:#}", def.yaml_path)),
    };
    let resources = match yaml::repository_resources(&text) {
        Ok(r) => r,
        Err(e) => return Usage::Unreadable(format!("could not parse {}: {e}", def.yaml_path)),
    };
    let (mut aliases, mut pinned, mut notes) = (Vec::new(), Vec::new(), Vec::new());
    for r in resources.into_iter().filter(|r| r.refers_to(&t.project, &t.repo, &def.project)) {
        match r.tracking(&t.base_ref) {
            Tracking::Follows => aliases.push(r.alias),
            Tracking::Unknown(expr) => {
                notes.push(format!("ref `{expr}` of `{}` is an expression; assumed to follow {}", r.alias, t.base_ref));
                aliases.push(r.alias);
            }
            Tracking::Pinned(p) => pinned.push(format!("`{}` pinned to {p}", r.alias)),
        }
    }
    match (aliases.is_empty(), pinned.is_empty()) {
        (true, true) => Usage::NotUsed,
        (true, false) => Usage::Pinned(pinned),
        _ => Usage::Uses { aliases, notes },
    }
}

pub fn analyze(ado: &dyn AzureDevOps, t: &Target, scope: &Scope) -> anyhow::Result<Report> {
    let parallel = scope.parallel.max(1);
    let mut notes = Vec::new();
    let projects = if scope.projects.is_empty() { ado.projects()? } else { scope.projects.clone() };

    let mut defs: Vec<PipelineDef> = Vec::new();
    for (project, result) in projects.iter().zip(par_map(&projects, parallel, |p| ado.yaml_pipelines(p))) {
        match result {
            Ok(d) => defs.extend(d),
            Err(e) => notes.push(format!("project {project}: could not list pipelines: {e:#}")),
        }
    }

    let usages = par_map(&defs, parallel, |d| usage(ado, d, t));
    let mut results = Vec::new();
    let mut to_preview: Vec<PreviewJob> = Vec::new();
    let mut other_hosts = 0;
    for (def, u) in defs.iter().zip(usages) {
        let result = |status, detail: Option<String>| PipelineResult {
            project: def.project.clone(),
            id: def.id,
            name: def.name.clone(),
            url: format!("{}/{}/_build?definitionId={}", ado.org_url(), enc(&def.project), def.id),
            status,
            detail,
            added: 0,
            removed: 0,
            diff: None,
        };
        match u {
            Usage::NotUsed => {}
            Usage::OtherHost => other_hosts += 1,
            Usage::Unreadable(e) => results.push(result(Status::Unavailable, Some(e))),
            Usage::Pinned(p) => results.push(result(Status::Pinned, Some(p.join(", ")))),
            Usage::OwnRepo => {
                let base = BTreeMap::from([("self".to_string(), t.base_ref.clone())]);
                let changed = BTreeMap::from([("self".to_string(), t.changed_ref.clone())]);
                to_preview.push(PreviewJob { def, base, changed, notes: Vec::new() });
            }
            Usage::Uses { aliases, notes } => {
                let mut base = BTreeMap::from([("self".to_string(), def.default_branch.clone())]);
                let mut changed = base.clone();
                for a in aliases {
                    base.insert(a.clone(), t.base_ref.clone());
                    changed.insert(a, t.changed_ref.clone());
                }
                to_preview.push(PreviewJob { def, base, changed, notes });
            }
        }
    }
    if other_hosts > 0 {
        notes.push(format!("{other_hosts} pipeline(s) with YAML outside Azure Repos were not checked"));
    }

    let consumers = to_preview.len() + results.iter().filter(|r| r.status == Status::Pinned).count();
    let previews = par_map(&to_preview, parallel, |job| {
        (ado.preview(&job.def.project, job.def.id, &job.base), ado.preview(&job.def.project, job.def.id, &job.changed))
    });
    for (PreviewJob { def, notes: extra, .. }, (before, after)) in to_preview.iter().zip(previews) {
        let mut r = classify(&before, &after, &t.base_ref, &t.changed_ref);
        r.project = def.project.clone();
        r.id = def.id;
        r.name = def.name.clone();
        r.url = format!("{}/{}/_build?definitionId={}", ado.org_url(), enc(&def.project), def.id);
        if !extra.is_empty() {
            let joined = extra.join("; ");
            r.detail = Some(match r.detail.take() {
                Some(d) => format!("{d} ({joined})"),
                None => joined,
            });
        }
        results.push(r);
    }

    results.sort_by(|a, b| a.status.cmp(&b.status).then_with(|| (&a.project, &a.name).cmp(&(&b.project, &b.name))));
    Ok(Report {
        org: ado.org_url().to_string(),
        template_repo: format!("{}/{}", t.project, t.repo),
        base_ref: t.base_ref.clone(),
        changed_ref: t.changed_ref.clone(),
        projects_scanned: projects.len(),
        yaml_pipelines: defs.len(),
        consumers,
        results,
        notes,
    })
}

/// Compares the two compiled pipelines. Identity fields are filled in by the caller.
pub fn classify(before: &Preview, after: &Preview, base_ref: &str, changed_ref: &str) -> PipelineResult {
    let mut r = PipelineResult {
        project: String::new(),
        id: 0,
        name: String::new(),
        url: String::new(),
        status: Status::Unchanged,
        detail: None,
        added: 0,
        removed: 0,
        diff: None,
    };
    match (before, after) {
        (Preview::Yaml(a), Preview::Yaml(b)) if a == b => {}
        (Preview::Yaml(a), Preview::Yaml(b)) => {
            let diff = TextDiff::from_lines(a.as_str(), b.as_str());
            for c in diff.iter_all_changes() {
                match c.tag() {
                    ChangeTag::Insert => r.added += 1,
                    ChangeTag::Delete => r.removed += 1,
                    ChangeTag::Equal => {}
                }
            }
            r.status = Status::Changed;
            r.diff = Some(diff.unified_diff().context_radius(2).header(base_ref, changed_ref).to_string());
        }
        (Preview::Yaml(_), Preview::CompileError(e)) => {
            r.status = Status::Breaks;
            r.detail = Some(e.clone());
        }
        (Preview::CompileError(_), Preview::Yaml(_)) => r.status = Status::Fixed,
        (Preview::CompileError(e), Preview::CompileError(_)) => {
            r.status = Status::AlreadyBroken;
            r.detail = Some(e.clone());
        }
        (Preview::Failed(e), _) | (_, Preview::Failed(e)) => {
            r.status = Status::Unavailable;
            r.detail = Some(e.clone());
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        let y = |s: &str| Preview::Yaml(s.to_string());
        let err = |s: &str| Preview::CompileError(s.to_string());
        let c = |a, b| classify(&a, &b, "refs/heads/main", "refs/heads/x");
        assert_eq!(c(y("a\n"), y("a\n")).status, Status::Unchanged);
        let changed = c(y("a\nb\n"), y("a\nc\nd\n"));
        assert_eq!((changed.status, changed.added, changed.removed), (Status::Changed, 2, 1));
        assert!(changed.diff.unwrap().contains("+c"));
        assert_eq!(c(y("a"), err("bad")).status, Status::Breaks);
        assert_eq!(c(err("bad"), y("a")).status, Status::Fixed);
        assert_eq!(c(err("bad"), err("bad")).status, Status::AlreadyBroken);
        assert_eq!(c(y("a"), Preview::Failed("403".into())).status, Status::Unavailable);
    }
}
