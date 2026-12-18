//! Minimal Azure DevOps REST client: projects, YAML pipelines, file contents and
//! pipeline *preview* (a dry run that compiles the pipeline and returns the final
//! YAML after all templates are expanded, without starting a run).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PipelineDef {
    pub project: String,
    pub id: u64,
    pub name: String,
    pub yaml_path: String,
    pub repo_id: String,
    pub repo_name: String,
    /// `TfsGit` for Azure Repos, `GitHub`, ...
    pub repo_type: String,
    pub default_branch: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Preview {
    /// The pipeline compiled; this is its final YAML.
    Yaml(String),
    /// The pipeline does not compile (template errors, missing files, bad parameters).
    CompileError(String),
    /// The preview could not be run (access, network, ...).
    Failed(String),
}

/// Everything templateguard needs from Azure DevOps. Implemented by [`RestClient`];
/// tests use a mock server.
pub trait AzureDevOps: Sync {
    fn org_url(&self) -> &str;
    fn projects(&self) -> Result<Vec<String>>;
    fn yaml_pipelines(&self, project: &str) -> Result<Vec<PipelineDef>>;
    fn file(&self, project: &str, repo_id: &str, path: &str, branch: &str) -> Result<String>;
    /// `repos` maps repository resource aliases (`self`, `templates`, ...) to refs.
    fn preview(&self, project: &str, pipeline_id: u64, repos: &BTreeMap<String, String>) -> Preview;
}

pub struct RestClient {
    agent: ureq::Agent,
    org: String,
    auth: String,
}

/// Azure DevOps' application id, for Entra ID tokens from the Azure CLI.
const AZURE_DEVOPS_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";

impl RestClient {
    pub fn connect(org_url: &str) -> Result<Self> {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            // OS trust store, so TLS-inspecting corporate proxies on self-hosted agents work.
            .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
            .build();
        Ok(Self { agent: config.into(), org: org_url.trim_end_matches('/').to_string(), auth: auth_header()? })
    }

    fn send(&self, req: ureq::RequestBuilder<ureq::typestate::WithoutBody>) -> Result<(u16, Value, Option<String>)> {
        let mut resp = req.header("Authorization", &self.auth).header("Accept", "application/json").call()?;
        Self::read(&mut resp)
    }

    fn read(resp: &mut ureq::http::Response<ureq::Body>) -> Result<(u16, Value, Option<String>)> {
        let status = resp.status().as_u16();
        let continuation = resp
            .headers()
            .get("x-ms-continuationtoken")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let text = resp.body_mut().read_to_string()?;
        // Sign-in pages (HTML) come back with 203 when the token is not accepted.
        if status == 203 || text.trim_start().starts_with('<') {
            bail!("Azure DevOps did not accept the credentials (HTTP {status})");
        }
        let body = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text)? };
        Ok((status, body, continuation))
    }

    fn get_json(&self, url: &str) -> Result<(Value, Option<String>)> {
        let (status, body, cont) = self.send(self.agent.get(url))?;
        if !(200..300).contains(&status) {
            bail!("HTTP {status} from {url}: {}", error_message(&body));
        }
        Ok((body, cont))
    }

    /// Follows `x-ms-continuationtoken` paging and collects `value` arrays.
    fn get_all(&self, url: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page_url = match &token {
                Some(t) => format!("{url}&continuationToken={}", enc(t)),
                None => url.to_string(),
            };
            let (body, next) = self.get_json(&page_url)?;
            out.extend(body.get("value").and_then(Value::as_array).cloned().unwrap_or_default());
            match next {
                Some(t) if !t.is_empty() && token.as_deref() != Some(t.as_str()) => token = Some(t),
                _ => return Ok(out),
            }
        }
    }
}

impl AzureDevOps for RestClient {
    fn org_url(&self) -> &str {
        &self.org
    }

    fn projects(&self) -> Result<Vec<String>> {
        let url = format!("{}/_apis/projects?api-version=7.1&$top=500", self.org);
        Ok(self
            .get_all(&url)?
            .iter()
            .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
            .collect())
    }

    fn yaml_pipelines(&self, project: &str) -> Result<Vec<PipelineDef>> {
        let url = format!(
            "{}/{}/_apis/build/definitions?api-version=7.1&includeAllProperties=true&$top=500",
            self.org,
            enc(project)
        );
        Ok(self.get_all(&url)?.iter().filter_map(|d| parse_definition(project, d)).collect())
    }

    fn file(&self, project: &str, repo_id: &str, path: &str, branch: &str) -> Result<String> {
        let url = format!(
            "{}/{}/_apis/git/repositories/{}/items?path={}&versionDescriptor.version={}&versionDescriptor.versionType=branch&includeContent=true&$format=json&api-version=7.1",
            self.org,
            enc(project),
            enc(repo_id),
            enc(path),
            enc(branch.strip_prefix("refs/heads/").unwrap_or(branch))
        );
        let (body, _) = self.get_json(&url)?;
        body.get("content").and_then(Value::as_str).map(str::to_string).context("file has no content")
    }

    fn preview(&self, project: &str, pipeline_id: u64, repos: &BTreeMap<String, String>) -> Preview {
        let url = format!("{}/{}/_apis/pipelines/{pipeline_id}/preview?api-version=7.1-preview.1", self.org, enc(project));
        let repositories: serde_json::Map<String, Value> =
            repos.iter().map(|(alias, r)| (alias.clone(), json!({ "refName": r }))).collect();
        let body = json!({ "previewRun": true, "resources": { "repositories": repositories } });
        let result = self
            .agent
            .post(&url)
            .header("Authorization", &self.auth)
            .header("Accept", "application/json")
            .send_json(&body)
            .map_err(anyhow::Error::from)
            .and_then(|mut r| Self::read(&mut r));
        match result {
            Ok((200..=299, body, _)) => match body.get("finalYaml").and_then(Value::as_str) {
                Some(y) => Preview::Yaml(y.to_string()),
                None => Preview::Failed("preview returned no finalYaml".into()),
            },
            // Validation errors: the YAML or a template does not compile.
            Ok((400, body, _)) => Preview::CompileError(error_message(&body)),
            Ok((status, body, _)) => Preview::Failed(format!("HTTP {status}: {}", error_message(&body))),
            Err(e) => Preview::Failed(format!("{e:#}")),
        }
    }
}

/// YAML pipelines only (designer/classic definitions have no YAML to preview);
/// disabled pipelines are skipped.
pub fn parse_definition(project: &str, d: &Value) -> Option<PipelineDef> {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let process = d.get("process")?;
    if process.get("type").and_then(Value::as_i64) != Some(2) {
        return None;
    }
    if s(d, "queueStatus").is_some_and(|q| q.eq_ignore_ascii_case("disabled")) {
        return None;
    }
    let repo = d.get("repository")?;
    Some(PipelineDef {
        project: project.to_string(),
        id: d.get("id")?.as_u64()?,
        name: s(d, "name")?,
        yaml_path: s(process, "yamlFilename")?,
        repo_id: s(repo, "id").unwrap_or_default(),
        repo_name: s(repo, "name").unwrap_or_default(),
        repo_type: s(repo, "type").unwrap_or_default(),
        default_branch: s(repo, "defaultBranch").unwrap_or_else(|| "refs/heads/main".into()),
    })
}

fn error_message(body: &Value) -> String {
    let msg = body
        .get("message")
        .or_else(|| body.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or("request failed");
    let msg = msg.trim();
    match msg.char_indices().nth(600) {
        Some((i, _)) => format!("{}…", &msg[..i]),
        None => msg.to_string(),
    }
}

/// In order: `AZURE_DEVOPS_PAT` (basic auth, an explicit choice), `AZURE_DEVOPS_TOKEN`
/// or `SYSTEM_ACCESSTOKEN` (the pipeline's own token) as bearer tokens, otherwise an
/// Entra ID token from `az login`.
fn auth_header() -> Result<String> {
    let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && !v.starts_with("$("));
    if let Some(pat) = var("AZURE_DEVOPS_PAT") {
        return Ok(format!("Basic {}", base64(&format!(":{pat}"))));
    }
    if let Some(t) = var("AZURE_DEVOPS_TOKEN").or_else(|| var("SYSTEM_ACCESSTOKEN")) {
        return Ok(format!("Bearer {t}"));
    }
    let az = if cfg!(windows) { "az.cmd" } else { "az" };
    let out = Command::new(az)
        .args(["account", "get-access-token", "--resource", AZURE_DEVOPS_RESOURCE, "--query", "accessToken", "-o", "tsv"])
        .output()
        .context("no Azure DevOps credentials: set SYSTEM_ACCESSTOKEN (in a pipeline) or AZURE_DEVOPS_PAT, or log in with `az login`")?;
    if !out.status.success() {
        bail!(
            "no Azure DevOps credentials: set SYSTEM_ACCESSTOKEN or AZURE_DEVOPS_PAT, or log in with `az login` ({})",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(format!("Bearer {}", String::from_utf8(out.stdout)?.trim()))
}

pub fn base64(input: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.as_bytes().chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Percent-encodes everything except unreserved URL characters.
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings() {
        assert_eq!(base64(":abc"), "OmFiYw==");
        assert_eq!(base64(":pat1"), "OnBhdDE=");
        assert_eq!(base64(":pat12"), "OnBhdDEy");
        assert_eq!(enc("My Project/a b"), "My%20Project%2Fa%20b");
    }

    #[test]
    fn only_enabled_yaml_definitions() {
        let yaml = json!({"id": 7, "name": "api-ci", "queueStatus": "enabled",
            "process": {"type": 2, "yamlFilename": "/azure-pipelines.yml"},
            "repository": {"id": "r1", "name": "api", "type": "TfsGit", "defaultBranch": "refs/heads/main"}});
        let def = parse_definition("WebShop", &yaml).unwrap();
        assert_eq!((def.id, def.yaml_path.as_str(), def.repo_type.as_str()), (7, "/azure-pipelines.yml", "TfsGit"));

        let classic = json!({"id": 8, "name": "old", "process": {"type": 1}, "repository": {}});
        assert!(parse_definition("WebShop", &classic).is_none());
        let mut disabled = yaml.clone();
        disabled["queueStatus"] = json!("disabled");
        assert!(parse_definition("WebShop", &disabled).is_none());
    }
}
