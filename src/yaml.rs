//! Reads the `resources.repositories` section of a pipeline's root YAML file:
//! that is where a pipeline declares the template repositories it uses.

use anyhow::Result;
use serde_norway::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct RepoResource {
    pub alias: String,
    /// `git` (Azure Repos), `github`, `bitbucket`, ...
    pub kind: String,
    pub name: String,
    pub git_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tracking {
    /// Uses the branch being changed, so merging the change affects it.
    Follows,
    /// Pinned to another ref (tag, release branch, commit): not affected by the merge.
    Pinned(String),
    /// The ref is a template expression; can't tell without running it.
    Unknown(String),
}

pub fn repository_resources(yaml: &str) -> Result<Vec<RepoResource>> {
    let doc: Value = serde_norway::from_str(yaml)?;
    let Some(repos) = doc.get("resources").and_then(|r| r.get("repositories")).and_then(Value::as_sequence) else {
        return Ok(Vec::new());
    };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(repos
        .iter()
        .filter_map(|r| {
            Some(RepoResource {
                alias: s(r, "repository")?,
                kind: s(r, "type").unwrap_or_else(|| "git".into()),
                name: s(r, "name")?,
                git_ref: s(r, "ref"),
            })
        })
        .collect())
}

/// `main` -> `refs/heads/main`; full refs stay as they are.
pub fn normalize_ref(r: &str) -> String {
    if r.starts_with("refs/") { r.to_string() } else { format!("refs/heads/{r}") }
}

impl RepoResource {
    /// Azure Repos resources are named `Project/Repo`, or just `Repo` within the
    /// consuming pipeline's own project.
    pub fn refers_to(&self, project: &str, repo: &str, consumer_project: &str) -> bool {
        if !self.kind.eq_ignore_ascii_case("git") {
            return false;
        }
        match self.name.split_once('/') {
            Some((p, r)) => p.eq_ignore_ascii_case(project) && r.eq_ignore_ascii_case(repo),
            None => consumer_project.eq_ignore_ascii_case(project) && self.name.eq_ignore_ascii_case(repo),
        }
    }

    /// Whether this resource follows `base_ref` (a missing `ref` means the
    /// repository's default branch, which is assumed to be `base_ref`).
    pub fn tracking(&self, base_ref: &str) -> Tracking {
        match self.git_ref.as_deref() {
            None => Tracking::Follows,
            Some(r) if r.contains("${{") || r.contains("$(") => Tracking::Unknown(r.to_string()),
            Some(r) if normalize_ref(r).eq_ignore_ascii_case(&normalize_ref(base_ref)) => Tracking::Follows,
            Some(r) => Tracking::Pinned(r.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
trigger: [main]
resources:
  repositories:
    - repository: templates
      type: git
      name: Platform/pipeline-templates
    - repository: pinned
      type: git
      name: Platform/pipeline-templates
      ref: refs/tags/v1.4.0
    - repository: local
      type: git
      name: pipeline-templates
      ref: main
    - repository: gh
      type: github
      name: acme/pipeline-templates
      endpoint: github
extends:
  template: stages.yml@templates
"#;

    #[test]
    fn finds_template_repositories_and_pins() {
        let r = repository_resources(YAML).unwrap();
        assert_eq!(r.len(), 4);
        let uses: Vec<_> = r.iter().filter(|x| x.refers_to("platform", "PIPELINE-TEMPLATES", "WebShop")).collect();
        assert_eq!(uses.iter().map(|x| x.alias.as_str()).collect::<Vec<_>>(), ["templates", "pinned"]);
        assert_eq!(uses[0].tracking("refs/heads/main"), Tracking::Follows);
        assert_eq!(uses[1].tracking("refs/heads/main"), Tracking::Pinned("refs/tags/v1.4.0".into()));

        // A bare repo name means "in the consuming pipeline's own project".
        assert!(r[2].refers_to("Platform", "pipeline-templates", "Platform"));
        assert!(!r[2].refers_to("Platform", "pipeline-templates", "WebShop"));
        assert_eq!(r[2].tracking("refs/heads/main"), Tracking::Follows);
        assert!(!r[3].refers_to("acme", "pipeline-templates", "WebShop"), "GitHub-hosted templates are not Azure Repos");
    }

    #[test]
    fn no_resources() {
        assert!(repository_resources("steps:\n- script: echo hi\n").unwrap().is_empty());
        let r = RepoResource { alias: "t".into(), kind: "git".into(), name: "x".into(), git_ref: Some("${{ variables.ref }}".into()) };
        assert!(matches!(r.tracking("refs/heads/main"), Tracking::Unknown(_)));
    }
}
