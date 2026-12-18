//! End-to-end: the real binary against a fake Azure DevOps organization.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

const CHANGED: &str = "refs/heads/feature/new-stage";

fn uses_templates(extra: &str) -> String {
    format!(
        "resources:\n  repositories:\n    - repository: templates\n      type: git\n      name: Platform/pipeline-templates\n{extra}extends:\n  template: stages.yml@templates\n"
    )
}

fn definition(id: u64, name: &str, repo: &str, repo_type: &str, process_type: i64) -> Value {
    json!({"id": id, "name": name, "queueStatus": "enabled",
        "process": {"type": process_type, "yamlFilename": "/azure-pipelines.yml"},
        "repository": {"id": format!("repo-{repo}"), "name": repo, "type": repo_type, "defaultBranch": "refs/heads/main"}})
}

/// Answers one request: (status, JSON body).
fn respond(method: &str, path: &str, body: &str) -> (u16, Value) {
    let path = path.split('?').next().unwrap_or_default();
    match (method, path) {
        ("GET", "/acme/_apis/projects") => (200, json!({"value": [{"name": "Platform"}, {"name": "WebShop"}, {"name": "Payments Team"}]})),
        ("GET", "/acme/Platform/_apis/build/definitions") => (200, json!({"value": [
            definition(1, "templates-ci", "pipeline-templates", "TfsGit", 2),
            definition(2, "classic-release", "pipeline-templates", "TfsGit", 1),
        ]})),
        ("GET", "/acme/WebShop/_apis/build/definitions") => (200, json!({"value": [
            definition(10, "api-ci", "api", "TfsGit", 2),
            definition(11, "web-ci", "web", "TfsGit", 2),
            definition(12, "legacy-ci", "legacy", "TfsGit", 2),
            definition(13, "docs-ci", "docs", "TfsGit", 2),
            definition(14, "gh-ci", "gh", "GitHub", 2),
        ]})),
        ("GET", "/acme/Payments%20Team/_apis/build/definitions") => (200, json!({"value": [definition(20, "payments-ci", "payments", "TfsGit", 2)]})),
        ("GET", p) if p.ends_with("/items") => {
            let content = match p {
                _ if p.contains("repo-api") || p.contains("repo-web") || p.contains("repo-payments") => uses_templates(""),
                _ if p.contains("repo-legacy") => uses_templates("      ref: refs/tags/v1.0.0\n"),
                _ => "steps:\n  - script: echo docs\n".to_string(),
            };
            (200, json!({"path": "/azure-pipelines.yml", "content": content}))
        }
        ("POST", p) if p.ends_with("/preview") => {
            let req: Value = serde_json::from_str(body).unwrap();
            let repos = &req["resources"]["repositories"];
            assert_eq!(req["previewRun"], true);
            let id: u64 = p.split('/').rev().nth(1).unwrap().parse().unwrap();
            let changed = repos.as_object().unwrap().values().any(|r| r["refName"] == CHANGED);
            if id == 1 {
                // Pipeline inside the template repo: only `self` is switched.
                assert!(repos.get("templates").is_none());
                return (200, json!({"finalYaml": "stages:\n- stage: lint\n"}));
            }
            assert_eq!(repos["self"]["refName"], "refs/heads/main", "consumer's own YAML stays on its default branch");
            match (id, changed) {
                (10, true) => (400, json!({"message": "/stages.yml@templates (Line: 5, Col: 3): Unexpected value 'foo'", "typeKey": "PipelineValidationException"})),
                (10, false) => (200, json!({"finalYaml": "stages:\n- stage: build\n"})),
                (11, false) => (200, json!({"finalYaml": "stages:\n- stage: build\n- stage: deploy\n"})),
                (11, true) => (200, json!({"finalYaml": "stages:\n- stage: build\n- stage: scan\n- stage: deploy\n"})),
                (20, _) => (400, json!({"message": "/stages.yml@templates: File not found"})),
                _ => panic!("unexpected preview of pipeline {id}"),
            }
        }
        _ => (404, json!({"message": format!("no route {method} {path}")})),
    }
}

fn handle(mut stream: TcpStream, log: &Mutex<Vec<String>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if n == 0 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let len: usize = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
    let mut parts = head.split_whitespace();
    let (method, path) = (parts.next().unwrap_or_default().to_string(), parts.next().unwrap_or_default().to_string());
    log.lock().unwrap().push(format!("{head}{body}"));
    let (status, json) = respond(&method, &path, &body);
    let json = json.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
}

fn fake_org() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/acme", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let l = l.clone();
            std::thread::spawn(move || handle(stream, &l));
        }
    });
    (url, log)
}

fn run(org: &str, extra: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_templateguard"));
    cmd.args(["--org", org, "--project", "Platform", "--repo", "pipeline-templates", "--changed-ref", "feature/new-stage", "--base-ref", "main"])
        .args(extra)
        .env("AZURE_DEVOPS_PAT", "test-pat");
    for v in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "SYSTEM_ACCESSTOKEN", "AZURE_DEVOPS_TOKEN"] {
        cmd.env_remove(v);
    }
    let out = cmd.output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn finds_breaking_and_changed_pipelines() {
    let (org, log) = fake_org();
    let (code, out, err) = run(&org, &[]);
    assert_eq!(code, 2, "a breaking pipeline fails the check\n{out}\n{err}");
    assert!(out.contains("Template change in Platform/pipeline-templates: refs/heads/feature/new-stage → refs/heads/main"), "{out}");
    assert!(out.contains("Scanned 7 YAML pipeline(s) in 3 project(s): 5 use this template repository"), "{out}");
    assert!(out.contains("1 break, 1 changed, 0 fixed, 1 already broken, 0 could not be checked, 1 pinned, 1 unchanged"), "{out}");
    assert!(out.contains("BREAKS     WebShop/api-ci (#10)"), "{out}");
    assert!(out.contains("Unexpected value 'foo'"), "{out}");
    assert!(out.contains("CHANGED    WebShop/web-ci (#11)  +1 -0 lines"), "{out}");
    assert!(out.contains("+- stage: scan"), "{out}");
    assert!(out.contains("BROKEN     Payments Team/payments-ci (#20)"), "{out}");
    assert!(out.contains("PINNED     WebShop/legacy-ci (#12)"), "{out}");
    assert!(out.contains("pinned to refs/tags/v1.0.0"), "{out}");
    assert!(out.contains("UNCHANGED  Platform/templates-ci (#1)"), "{out}");
    assert!(out.contains("1 pipeline(s) with YAML outside Azure Repos were not checked"), "{out}");
    assert!(!out.contains("docs-ci") && !out.contains("classic-release"), "{out}");

    let requests = log.lock().unwrap();
    assert!(requests.iter().all(|r| r.contains(&format!("Basic {}", templateguard::ado::base64(":test-pat")))));
    // Pinned and unrelated pipelines are never previewed: 4 consumers x 2 previews.
    assert_eq!(requests.iter().filter(|r| r.starts_with("POST")).count(), 8);
}

#[test]
fn json_markdown_and_exit_codes() {
    let (org, _) = fake_org();
    let (code, out, _) = run(&org, &["-f", "json", "--fail-on", "never"]);
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["consumers"], 5);
    assert_eq!(v["results"][0]["status"], "breaks");
    assert_eq!(v["results"][0]["url"], format!("{org}/WebShop/_build?definitionId=10"));

    let (_, out, _) = run(&org, &["-f", "azure"]);
    assert!(out.contains("##vso[task.logissue type=error]BREAKS WebShop/api-ci (#10)"), "{out}");

    let md_path = std::env::temp_dir().join(format!("templateguard-{}.md", std::process::id()));
    let (_, _, _) = run(&org, &["--markdown-file", md_path.to_str().unwrap(), "--fail-on", "never"]);
    let md = std::fs::read_to_string(&md_path).unwrap();
    assert!(md.contains("| 🔴 BREAKS | [WebShop/api-ci (#10)]("), "{md}");
    assert!(md.contains("```diff"), "{md}");
    let _ = std::fs::remove_file(md_path);
}

#[test]
fn scan_only_selected_projects() {
    let (org, _) = fake_org();
    let (code, out, _) = run(&org, &["--scan-project", "Payments Team", "--fail-on", "changes"]);
    assert_eq!(code, 0, "only an already-broken pipeline: nothing caused by this change\n{out}");
    assert!(out.contains("Scanned 1 YAML pipeline(s) in 1 project(s): 1 use this template repository"), "{out}");
}

#[test]
fn same_branch_is_a_no_op() {
    let out = Command::new(env!("CARGO_BIN_EXE_templateguard"))
        .args(["--org", "http://127.0.0.1:9/acme", "--project", "P", "--repo", "r", "--changed-ref", "refs/heads/main", "--base-ref", "main"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("Nothing to compare"));
}
