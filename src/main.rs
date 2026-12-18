use anyhow::Context;
use clap::{Parser, ValueEnum};
use std::process::ExitCode;
use templateguard::ado::RestClient;
use templateguard::impact::{analyze, Scope, Status, Target};
use templateguard::report::{render, Format};
use templateguard::yaml::normalize_ref;

/// Shows what a change to a shared Azure DevOps YAML template repository does to
/// every pipeline that uses it: which ones break, which ones change, before merging.
///
/// Inside an Azure DevOps pull-request build every option has a default from the
/// pipeline's variables, so `templateguard` alone is enough.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Organization URL, e.g. https://dev.azure.com/acme
    #[arg(long, env = "SYSTEM_COLLECTIONURI")]
    org: String,

    /// Project that holds the template repository
    #[arg(long, env = "SYSTEM_TEAMPROJECT")]
    project: String,

    /// Name of the template repository
    #[arg(long, env = "BUILD_REPOSITORY_NAME")]
    repo: String,

    /// Branch with the change (default: the pull request's source branch, else the build's branch)
    #[arg(long, env = "SYSTEM_PULLREQUEST_SOURCEBRANCH")]
    changed_ref: Option<String>,

    /// Branch the change will be merged into (default: the pull request's target branch, else main)
    #[arg(long, env = "SYSTEM_PULLREQUEST_TARGETBRANCH", default_value = "refs/heads/main")]
    base_ref: String,

    /// Only scan these projects (repeatable); default: every project in the organization
    #[arg(long = "scan-project", value_name = "PROJECT")]
    scan_projects: Vec<String>,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    format: Format,

    /// Also write the Markdown report to this file (for pipeline summary pages)
    #[arg(long, value_name = "PATH")]
    markdown_file: Option<std::path::PathBuf>,

    /// Exit with code 2 when a pipeline breaks (default), or also when one changes
    #[arg(long, value_enum, default_value_t = FailOn::Breaks)]
    fail_on: FailOn,

    /// Concurrent requests to Azure DevOps
    #[arg(long, default_value_t = 8)]
    parallel: usize,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum FailOn {
    Breaks,
    Changes,
    Never,
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let changed = cli
        .changed_ref
        .clone()
        .or_else(|| std::env::var("BUILD_SOURCEBRANCH").ok())
        .filter(|r| !r.is_empty())
        .context("no changed branch: pass --changed-ref (or run in a pull-request build)")?;
    let target = Target {
        project: cli.project.clone(),
        repo: cli.repo.clone(),
        base_ref: normalize_ref(&cli.base_ref),
        changed_ref: normalize_ref(&changed),
    };
    if target.base_ref.eq_ignore_ascii_case(&target.changed_ref) {
        println!("Nothing to compare: the changed branch is the base branch ({}).", target.base_ref);
        return Ok(ExitCode::SUCCESS);
    }

    let client = RestClient::connect(&cli.org)?;
    let scope = Scope { projects: cli.scan_projects.clone(), parallel: cli.parallel };
    let report = analyze(&client, &target, &scope)?;

    print!("{}", render(&report, cli.format));
    if let Some(path) = &cli.markdown_file {
        std::fs::write(path, render(&report, Format::Markdown)).with_context(|| format!("writing {}", path.display()))?;
    }
    let failed = match cli.fail_on {
        FailOn::Breaks => report.count(Status::Breaks) > 0,
        FailOn::Changes => report.count(Status::Breaks) + report.count(Status::Changed) > 0,
        FailOn::Never => false,
    };
    Ok(if failed { ExitCode::from(2) } else { ExitCode::SUCCESS })
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("templateguard: error: {e:#}");
            ExitCode::from(1)
        }
    }
}
