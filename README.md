# templateguard

**See what a change to a shared Azure DevOps YAML template does to every pipeline that uses it, before you merge.**

Platform teams keep pipeline templates in one repository that dozens of pipelines use. Today a
template change is merged blind: nothing tests the pipelines that depend on it, and you find out
when their builds start failing.

templateguard runs as a check on the template repository's pull request:

1. Finds every pipeline in the organization that uses the template repository.
2. Compiles each one twice with Azure DevOps' own **preview** (a dry run: nothing is queued or
   executed): once with the current templates, once with the pull request's branch.
3. Reports what happened to each pipeline:

```
Template change in Platform/pipeline-templates: refs/heads/feature/new-stage → refs/heads/main
Scanned 7 YAML pipeline(s) in 3 project(s): 5 use this template repository
1 break, 1 changed, 0 fixed, 1 already broken, 0 could not be checked, 1 pinned, 1 unchanged

BREAKS     WebShop/api-ci (#10)
           /stages.yml@templates (Line: 5, Col: 3): Unexpected value 'foo'

CHANGED    WebShop/web-ci (#11)  +1 -0 lines
           --- refs/heads/main
           +++ refs/heads/feature/new-stage
           @@ -1,3 +1,4 @@
            stages:
            - stage: build
           +- stage: scan
            - stage: deploy

BROKEN     Payments Team/payments-ci (#20)
           /stages.yml@templates: File not found

PINNED     WebShop/legacy-ci (#12)
           `templates` pinned to refs/tags/v1.0.0

UNCHANGED  Platform/templates-ci (#1)
```

| Result | Meaning |
|---|---|
| **BREAKS** | compiles today, fails with the change. Fails the check. |
| **CHANGED** | compiles both ways, but the final pipeline is different (diff shown) |
| **FIXED** | fails today, compiles with the change |
| **BROKEN** | fails both ways, so this change didn't cause it |
| **PINNED** | uses the templates at a tag/other branch, so merging doesn't affect it |
| **UNCHANGED** | compiles to exactly the same pipeline |

Because it uses Azure DevOps' own compiler, results are exactly what Azure DevOps would run:
template expressions, parameters, conditions and nested templates included.

## Add it to your template repository (one step)

In the template repository, create a pipeline and add it as a **build validation** branch policy
on `main`:

```yaml
resources:
  repositories:
    - repository: templateguard
      type: github
      name: rA9-001/templateguard
      endpoint: my-github-connection   # any GitHub service connection
      ref: refs/tags/v0.1.0

trigger: none

steps:
  - template: templates/templateguard.yml@templateguard
    # parameters:
    #   failOn: breaks              # breaks (default) | changes | never
    #   scanProjects: [WebShop, Payments]
    #   patVariable: templateguardPat
```

The organization, project, repository and pull-request branches come from the pipeline's
predefined variables. The result appears as pipeline errors and on the run's **Extensions** tab.

### Permissions

templateguard reads pipelines and repositories in **other** projects, so the identity it runs as needs:

- **Read** on the repositories and **View build pipeline** on the pipelines it should check;
- permission to **preview** those pipelines. Preview never starts a run, but Azure DevOps may
  require **Queue builds** for it.

With the pipeline's own token (`System.AccessToken`, the default), also turn off *"Limit job
authorization scope to current project for non-release pipelines"* in the project settings, or the
token can't see other projects. Alternatively, store a read-only PAT as a secret variable and pass
its name in `patVariable`.

## Command line

```sh
az login        # or set AZURE_DEVOPS_PAT
templateguard --org https://dev.azure.com/acme --project Platform --repo pipeline-templates \
  --changed-ref feature/new-stage --base-ref main
```

| Option | |
|---|---|
| `--org`, `--project`, `--repo` | the template repository (defaults from pipeline variables) |
| `--changed-ref`, `--base-ref` | the branch with the change, and the one it merges into (default `main`) |
| `--scan-project <name>` | only scan these projects (repeatable; default all) |
| `-f, --format` | `text` (default), `markdown`, `azure`, `json` |
| `--markdown-file <path>` | also write the Markdown report |
| `--fail-on` | `breaks` (default), `changes`, `never`. Exit code `2` when it fails |
| `--parallel <n>` | concurrent requests to Azure DevOps (default 8) |

Credentials, in order: `AZURE_DEVOPS_PAT`, `AZURE_DEVOPS_TOKEN` / `SYSTEM_ACCESSTOKEN`, then `az login`.

## Limits (for now)

- The template repository and the consuming pipelines' YAML must be in **Azure Repos**.
  Pipelines whose YAML is on GitHub are listed as not checked.
- A pipeline counts as a user of the templates when its root YAML declares the template
  repository under `resources.repositories`. A missing `ref` is taken to mean the base branch.
- Runtime parameters use their defaults. A pipeline with required parameters and no defaults
  shows as BROKEN.

## Releasing

Bump `version` in `Cargo.toml` and push to `main`: the release workflow builds Linux, macOS and
Windows binaries and publishes release `vX.Y.Z` automatically. Then update the default `version`
in the pipeline templates (`templates/*.yml`) to the new tag.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
