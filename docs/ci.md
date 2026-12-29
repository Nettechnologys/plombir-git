# Pipeline configuration — `.plombir-git-ci.yml`

This is the reference for Plombir Git's **native** pipeline format: the file you
commit to the root of your own repository. The alternative format, Gitea
Actions (`.forgejo/workflows/*.yml`, `.gitea/workflows/*.yml` or `.github/workflows/*.yml`), has its own page —
[the supported subset](gitea-actions.md). Read that one rather than Gitea's or
GitHub's: Plombir Git implements a subset of Actions, and a workflow that is valid
by their documentation is often refused whole by this engine.

**Where the file goes:** `.plombir-git-ci.yml` in the repository root, at the
commit being built. The engine reads it from the commit, not from a checkout,
so a pipeline always runs the configuration that was committed with the code.

**Which format wins:** the Actions workflows are tried first, from the first of
`.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` the commit has —
Forgejo's order. The native file is used when none of these directories is at
the commit, or when no workflow in the one read is triggered by this event, and
its own [`on`](#on) has to name the event too. If
nothing exists the trigger is refused with a message naming every path. Workflows that exist but sit out the event are not
that refusal: a push to the branch of a repository whose only workflow is
`on: pull_request` simply runs nothing — no pipeline, the way Gitea and GitHub
treat it — while a manual run or a retry of such an event answers `400` naming
the event and the ref. A manual run takes a branch or a tag; any other ref, such
as the ones the server keeps for pull requests, is answered like one that does not
exist. The native format is also the supported escape hatch
for everything the Actions subset cannot express.

**Which events start it:** a file that does not say runs for a push, for a manual
run and for the [merge queue](features.md#merge-queue), and **not for a pull
request**. The key [`on`](#on) chooses.

**Unknown keys are refused, not ignored.** Every job block, the `concurrency`
block and the `cache` block carry a closed schema: a misspelled key fails the
trigger with the parser's line and column instead of quietly changing nothing.
That is why this page exists — the names below are the whole vocabulary, and
guessing one costs you a red pipeline.

**Size ceiling.** The engine must hold the complete YAML document while parsing
it, so a native config larger than the following number of bytes is refused by
name before its blob is loaded:

<!-- inventory: native-ci-size-ceiling -->

```text
1048576
```

## A complete example

Every key the format accepts, in one file:

```yaml
on:
  - push
  - workflow_dispatch

stages:
  - build
  - test
  - deploy

concurrency:
  group: ci-${{ branch }}
  cancel_in_progress: true

build:
  stage: build
  image: rust:1.75
  script:
    - cargo build --locked --release
  variables:
    CARGO_TERM_COLOR: "always"
  timeout_seconds: 1800
  tags:
    - linux
  cache:
    key: cargo-${CI_REF}
    paths:
      - target
  artifacts:
    name: release-binaries
    paths:
      - target/release/plombir-git

test:
  stage: test
  image: rust:1.75
  script:
    - cargo test --all
  matrix:
    features:
      - default
      - all-features

lint:
  stage: test
  image: rust:1.75
  script:
    - cargo clippy --all-targets -- -D warnings
  if: github.event_name == 'push'
  allow_failure: true

deploy:
  stage: deploy
  image: alpine:3.20
  script:
    - ./scripts/deploy.sh
  only:
    - main
  when: manual
  environment: production
```

## Top level

| Key | Type | Meaning |
|-----|------|---------|
| `on` | string or list of strings | The events that start the file. See [`on`](#on). |
| `stages` | list of strings | Stage names, in execution order. Jobs of one stage run together; the next stage starts when the previous one finishes. Jobs of a stage are started and shown in the order of the file. Optional — see the note below. |
| `concurrency` | block | Serializes or cancels pipelines that share a group. See [Concurrency](#concurrency). |
| *anything else* | block | A **job**. The key is the job's name and the value is a [job block](#jobs). |

> **Every stage a job names must be listed in `stages`.** A job whose `stage`
> is not among them fails the trigger by name — you get a message naming the
> job, the stage it asked for and the stages this file declares, never a
> pipeline that runs without the job.
>
> **A job with no `stage:` needs no `stages:`.** It is put in a stage literally
> called `default`, and that stage is created for you: a file that declares only
> jobs runs all of them, in one `default` stage. When the file *does* list
> stages, the synthesized `default` runs after all of them — list `default`
> among your `stages` yourself to place it somewhere else.
>
> Two more rules on the same surface: `stages` may not list one name twice (the
> second declaration would take the jobs and leave the first stage permanently
> empty), and a file that declares no jobs at all is refused rather than run as
> an empty, and therefore green, pipeline.

## `on`

Which events start the file, one name or a list of them:

```yaml
on: [push, pull_request]

check:
  image: python:3-slim
  script:
    - python3 ci/check.py
```

| Event | Emitted by | Without `on` |
|-------|------------|--------------|
| `push` | A push of a branch or a tag. | runs |
| `pull_request` | A pull request opened, updated or reopened. | **does not run** |
| `workflow_dispatch` | The Run button, or the API. | runs |
| `merge_group` | The merge queue's speculative merge. | runs |

With the key the file runs for what it names and for nothing else. `on: pull_request`
alone starts nothing on a push, has no manual run, and has no pipeline for the merge
queue, which then merges by the checks of the pull request alone. The form of a manual
run and the pull request in the queue say which event is missing.

- **A pull request** runs the file and the code of its head, not those of its base. The
  head of a fork, or of an agent, is not read before somebody with write access has
  approved it. `CI_EVENT` and `github.event_name` are `pull_request`, `CI_REF` is
  `refs/pull/<n>/head`, `CI_HEAD_REF` and `CI_BASE_REF` name the two branches. A job
  with [`only`](#only) and the name of a branch is left out: that is not its ref.
- **`on: [push, pull_request]` starts two pipelines at one commit** when the branch of an
  open pull request is pushed, one for each event. To check only what is to be merged,
  write `on: pull_request`. A [`concurrency`](#concurrency) group with `${{ ref }}` in it
  and `cancel_in_progress: true` stops the run of the older commit in each of the two;
  one group for both would have them cancel each other.
- **A [branch rule](branch-protection.md#which-status-checks-count) goes by the pipeline
  of the pull request** when there are two. One that names no checks lets the merge
  through when that one is green, also when the pipeline of the push has failed: name
  the jobs, or do without `push`. A job the rule names and the pull request's pipeline
  skipped, for its `if: github.event_name == 'push'`, is looked for in the pipeline of
  the push.
- **There are no filters** of branches or paths here, as an Actions workflow has under
  its `on`. A job has [`only`](#only) and [`if`](#if).
- An unknown name, a name that is there twice, an empty list or an empty value is
  refused, with the name. `schedule` and `workflow_call` are for Actions workflows. An
  event that [only GitHub has](gitea-actions.md#events-github-has-and-plombir-git-does-not),
  such as `release`, is no mistake: a skipped job `CI configuration: .plombir-git-ci.yml`
  tells of it, and a file that names no other never runs.
- A job may still be called `on`: a block with a `script` is a job there as well.
- YAML 1.1 reads an unquoted `on` as `true`. Plombir Git does not, but an editor or a
  linter may complain; `"on":` is the same key.

## Jobs

A job's name is its key at the top level of the document; the block underneath
it takes these keys, of which only `script` is required:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `script` | list of strings | — | The shell commands to run, in order. **Required.** |
| `stage` | string | `default` | The stage this job belongs to. Must appear in `stages`. |
| `image` | string | none | Container image to run the job in. |
| `only` | list of strings | run always | Run this job only on these refs. |
| `variables` | map string→string | none | Environment variables for the job's script. |
| `when` | string | `on_success` | `on_success` or `manual`. |
| `if` | string | run always | Condition evaluated before the job is scheduled. Also spelled `condition`. |
| `environment` | string | none | Name of an existing deployment environment; a protected one pauses the job for approval. |
| `allow_failure` | bool | `false` | A failure of this job does not fail the pipeline. |
| `timeout_seconds` | integer | instance default | Per-job execution timeout, `1`–`86400` (24 h). |
| `tags` | list of strings | any runner | Runner labels required to pick this job up. |
| `matrix` | map string→list of strings | none | Expand the job into one run per combination. See [Matrix](#matrix). |
| `cache` | block | none | Directories carried between runs. See [Cache](#cache). |
| `artifacts` | block | none | Files published for download after the job succeeds. See [Artifacts](#artifacts). |

### `script`

The lines are handed to `sh -c` as one program, prefixed with `set -e`, so the
**first** failing command fails the job. Without that prefix a shell reports the
exit code of the *last* command it ran, and a job would go green on a failed
test whenever a later line succeeded. If you write `set -e` yourself as the
first line it is not added twice.

### What the job sees

The workspace and the environment differ by where the job runs, and a script
that reads its history or its locale has to know which one it got.

| | Embedded runner, on the host | Embedded runner, in a container | External runner (`forgekeep-runner`) |
|---|---|---|---|
| Workspace | `git worktree add --detach` of the repository at the pipeline's commit, with the full history | The same worktree, mounted at `/workspace` | A **snapshot** of the commit's tree (`git archive`): the files as they are committed, those marked `export-ignore` too, `export-subst` not applied, and **no `.git`** |
| `git rev-parse HEAD`, `git log`, `git ls-files` | Work | Fail: the worktree's `.git` is a link to the server's repository on the host, which is not mounted into the container | Fail with "not a git repository" |

Wherever `git` cannot see the workspace, `CI_COMMIT_SHA` is the commit and the
one place the job learns it. A step that needs the history has to fetch it
itself.

The environment the script starts from:

| | On the host (no `image`) | In a container (`image`) |
|---|---|---|
| Shell | `sh -c` | `sh -c` inside the image |
| `HOME` | The job's workspace | `/tmp` — a directory every uid can write; the workspace is not mounted under it. `/workspace` for a job whose cache or artifact [names `~`](#paths-and-patterns) |
| `PATH` | The runner's own `PATH` | The image's `PATH` |
| `LANG`, `LC_*` | The runner's own `LANG` | The image's, which for most images is **unset**: the script runs in the C locale, so `grep`, `sort` and `tr` treat a multi-byte character as several bytes |

`HOME`, `PATH`, `LANG` and `LC_*` set under [`variables`](#variables) do not
reach a container, for the reason given there. A job that needs UTF-8 exports
the locale on the first line of its script (`export LC_ALL=C.UTF-8`); a check
that asserts something about `HOME` — "the temporary directory is not inside
the home directory" — sees `/tmp` as both in a container.
A job whose cache or artifact names `~` is the exception: its `HOME` is the
workspace there too.

### How large the commit may be

A job works on the whole commit, laid out on the disk of the runner. The operator
sets how much that may be, in `[ci]` of the server's configuration, for the
server's own runner and for external ones alike:

| Key | Default | Meaning |
|-----|---------|---------|
| `workspace_max_files` | `2000000` | Files and directories of the commit. `0` removes the limit. |
| `workspace_max_mb` | `20480` | The bytes of its files together, in MiB. `0` removes the limit. |

The size is taken before anything is written. A commit past a limit fails its
jobs, and the log says how large it is, what is allowed and which key allows it.
Submodules and LFS objects are not laid out, so a submodule counts as one empty
directory and an LFS file as its pointer. While `workspace_max_files` is on, the
paths together may be 512 MiB at most.

### How large what a job leaves may be

One archive of a cache or of an artifact may be 1024 MiB. The operator changes
that in `[ci]` of the server's configuration:

| Key | Default | Meaning |
|-----|---------|---------|
| `archive_max_mb` | `1024` | One archive, in MiB. `0` removes the limit. |

As on GitHub, and on the server's own runner and an external one alike, an
artifact past the limit fails the job, and a cache past it is only not saved and
is a line in the log. The writing stops at the limit. An archive also has to fit
the repository's quota, if there is one, and what a proxy in front of the server
lets through. An artifact that is answered with `413` for either fails the job too,
and the log has the answer.

Artifacts are packed after the last step, so a step of the same job with
`if: failure()` does not run then; a job that `needs` this one and has
`if: failure()` does.

An external runner of an older release does not know the limit: it sends up to
1024 MiB, and when the server refuses the archive, its job stays successful and
the log names the refusal.

### `image`

The image the job runs in. Two instance-level settings decide whether a job is
runnable at all, and both refuse loudly rather than falling back:

- `image` is set but Docker execution is disabled on the instance — the job
  fails immediately. Running a container-targeted script on the host would give
  it the server's own permissions.
- `image` is **not** set and host execution is disabled (`ci.allow_host_runner`
  is `false`, which is the default) — the job fails immediately. Give the job an
  image, route it to a dedicated runner with `tags` (which needs
  `ci.external_runners`, see [`tags`](#tags)), or have the operator name an
  [image for one of its labels](#an-image-for-a-label) or enable host execution on a
  trusted instance.

**An external runner runs such a job unless it is told not to:** as a shell on its
own host, as the user the runner runs as, so whoever may push a workflow may run
code there. Turn `containers_only` on in its `runner.toml`
([Jobs only in containers](runner.md#jobs-only-in-containers)) if it has Docker:
then the job waits for a runner that takes it, and its log says why. Otherwise give
the runner its own user and a machine, or a virtual machine, that holds nothing
the authors of its jobs may not read.

So a default instance — Docker execution off, host execution off, no external
runners — runs no job at all. The operator turns one of the three on first; with
Docker on, every job wants an `image`, its own or that of its label.

The value must be an image reference, `[registry[:port]/]path[:tag][@digest]`
(an IPv6 registry is written in brackets, digests are `sha256:`, `sha384:` or
`sha512:`). Anything else — `--privileged`, `-v/:/host` — is refused when the
pipeline is created, with the job and the rule in the error, and the runners
refuse it again before they create a container.

**The image needs `sh`, and its `ENTRYPOINT` and `CMD` do not run.** The job's script,
or its steps, are what the container runs. So an image made for one command, such as
`hashicorp/terraform`, works as it is, and what its `ENTRYPOINT` would have prepared is
for the script to do. The variables and the `PATH` of the image hold; the directory is
`/workspace`, whatever its `WORKDIR` says. An image without a shell fails the job, and
the log says so. A service is the other way round: it runs its image as it is.

**Rootful and rootless Docker are both supported.** The container runs with
`--cap-drop ALL`, so it can write to the mounted workspace only as the
workspace's owner. On a rootful daemon that is the runner's own uid and gid
(`--user <uid>:<gid>`). On a rootless daemon — `docker info` lists
`name=rootless` under its security options — a container's uid is mapped onto
a subordinate id of the daemon's user, so the runner's uid would not own the
workspace inside the container; the job runs as the container's root
(`--user 0:0`) instead, which is the daemon's user on the host, and the
capabilities stay dropped. That needs the runner to run as the user that runs
the rootless daemon. The runner asks the daemon once per process; when
`docker info` does not answer, the job runs as the runner's uid and its log
says that writing to `/workspace` may fail on a rootless daemon.

#### An image for a label

Nearly every Actions workflow says `runs-on: ubuntu-latest` and names no container.
The operator says once what such a label means, and the workflow runs as it is:

```toml
[ci]
docker = true
label_images = { "ubuntu-latest" = "node:22-bookworm" }
```

- A job **without** an `image` (`container:` in an Actions workflow) that asks for
  the label, in `runs-on:` or in [`tags`](#tags), runs in that image. An image the
  job names itself comes first.
- The label must also be among `ci.runner_labels`, or the server's own runner does not
  take the job. `self-hosted`, `ubuntu-latest` and the other `ubuntu-*` are there unless
  the setting names others.
- Of several labels the first one in the job's own order that has an image decides.
  Upper and lower case are the same, and two entries that differ in nothing else stop
  the start, as an entry does that is no image.
- It is a job in a container like any other: services, caches, artifacts and actions
  work the same, `ci.allow_host_runner` does not matter for it, and with
  `ci.docker = false` it is refused rather than run on the host.
- The first line of its log names the image, the label and the setting.

The setting is only for the server's own runner. An external runner has a
[`label_images`](runner.md#an-image-for-a-label) of its own, in its `runner.toml`.
Without the setting no label has an image.

The image needs `bash` and `git`, and Node.js for JavaScript actions
(`actions/setup-node` and most others). It is not the machine GitHub gives a job:
that one has hundreds of programs installed, and a workflow that relies on one of
them needs an image that has it, or a step that installs it. These run the starter
workflows of GitHub unchanged:

| Label | Image | For |
|-------|-------|-----|
| `ubuntu-latest` | `node:22-bookworm` | Node.js, and what an action such as `setup-node` or `setup-go` installs. Has Git, Python 3 and a C compiler |
| `ubuntu-latest` | `rust:1-bookworm` | Rust, with `run:` steps only: it has no Node.js |

Actions such as `actions/setup-node` also have to be
allowed to load from where they are: `[ci]` `actions_sources`, see
[Composite actions](gitea-actions.md#composite-actions).

### `only`

Plain string equality against the ref — no globs, no patterns. Each entry is
compared with both the short branch name and the full ref, so `main` and
`refs/heads/main` both match a push to `main`. A job whose `only` list matches
nothing is left out of the pipeline.

### `variables`

Exported into the job's environment. Names must look like `[A-Za-z_][A-Za-z0-9_]*`;
a name that does not is refused when the pipeline is created. A name the runner
sets itself (`CI`, `CI_*`, `PLOMBIR_GIT`, `PLOMBIR_GIT_DOLLAR`) is ignored, and
the job log says which ones.

A job that runs in a container gets its variables through the runner's own
`docker` client, which runs on the host. Names that would reconfigure that
client — `PATH`, `HOME`, `LANG`, `LC_*`, `TMPDIR`, `XDG_RUNTIME_DIR`, `LD_*`,
`DOCKER_*`, `*_PROXY`, `SSL_CERT_*`, the Go runtime's
`GOMAXPROCS`/`GOGC`/`GODEBUG`/… — are not passed to the container, and the job
log names each one. Set the value under another name and export it in the
script if the job needs it.

The image is found or pulled first, by a separate `docker` client that carries
none of the job's variables; only that one can start a registry credential
helper. The container then starts from the image's ID with `--pull never`. So
the variables a credential helper reads — every `AWS_*` (`AWS_PROFILE`
included), `GOOGLE_APPLICATION_CREDENTIALS`, `CLOUDSDK_*` — are ordinary job
variables and reach the container, and a missing image is always pulled with
the runner operator's credentials, never the job's. The pull's output opens the
job log.

The runner supplies these on its own: `CI_PIPELINE_ID`, `CI_COMMIT_SHA`,
`CI_SHA`, `CI_REF`, `CI_REF_NAME` (`CI_REF` by its short name: `main`, `v1.2`),
`CI_EVENT`, `CI_REPOSITORY`, `CI_REPOSITORY_OWNER`,
`CI_HEAD_REF` and `CI_BASE_REF` — the branch a pull request comes from and the
one it targets, empty for every other event — and, where a job token is issued,
`CI_JOB_TOKEN`. An agent run's job is issued none (see
[Agents](agents.md#what-the-agent-can-and-cannot-do)). A run of an Actions
workflow's `on: schedule` also gets `CI_EVENT_SCHEDULE`, the cron entry that
fired.

### `when`

`on_success` (the default) runs the job as part of the pipeline. `manual` holds
it until someone with write access starts it from the UI or the API, which is
possible once the stages before it have finished. Until then the pipeline page
shows what the job waits for in place of the button, and the API answers `409`.
The manual jobs of one stage are started one after another: the next can be once
the one before it has finished. Any other value is refused with a message naming
the job and the two accepted values.

A job that waits for a person has a `gate` in the API's answer for its pipeline
and for the job itself. It says what the job waits for (`action`: `play` or
`approve`), whether the caller may do that now (`allowed`), and why not
(`reason`):

| `reason` | |
|---|---|
| `not_reached` | The pipeline does not wait at this job yet, or not any more. |
| `group_over` | The pipeline checks a [merge group](features.md#merge-queue) that has failed, or that has left the merge queue. |
| `sign_in` | The caller is not signed in. |
| `no_write_access` | Only somebody with write access starts a manual job. |
| `not_an_approver` | The caller may not approve this [environment](#environment). |
| `needs_person` | The caller is a bot, and an environment is approved by a person. |
| `already_approved` | The caller has approved, and more approvals are needed. |
| `held_code` | Nobody with write access has approved CI of this code, which comes from outside the repository or from an agent. |
| `no_environment` | The environment was deleted or is no longer protected. |

It does not say who else could approve.

### `if`

A small, deliberately limited expression evaluated **before the job is
scheduled**, against the event that triggered the pipeline. `condition:` is
accepted as a synonym.

- Contexts: `github.ref`, `github.ref_name`, `github.event_name`, `github.sha`,
  `github.repository`, `github.repository_owner`; plus `env.NAME` for the job's
  variables and `matrix.NAME` for the current matrix variant.
- Operators: `!`, `<`, `<=`, `>`, `>=`, `==`, `!=`, `&&`, `||`, parentheses;
  numbers, `null`, `true` / `false`, and string literals in single quotes, a quote
  inside one doubled (`'it''s'`) as on GitHub, a backslash an ordinary character.
  Two texts are compared without regard to case, values of different types as
  numbers, as on GitHub: `true == 'true'` is false. A `matrix.NAME` is a text here
  that also equals the boolean it spells.
- Functions: `startsWith(a, b)`, `endsWith(a, b)`, `contains(a, b)`,
  `format('{0}', a)`, `join(list, ',')`, `fromJSON(text)`,
  `case(condition, value, …, otherwise)`, `success()`. What each does is described
  with the [`if:` of a workflow](gitea-actions.md#if).

`if` chooses among the jobs of a pipeline that has started, and starts none: with
`github.event_name == 'pull_request'` a job is skipped every time unless
[`on`](#on) names that event. In the example above `lint` runs for a push and is
skipped in a manual run.

Anything else — an unknown context name, an unsupported function — is refused
when the pipeline is triggered, naming the job and the reason.

A job whose condition is false is `skipped`. It does not fail the pipeline: beside a
job that ran and passed, the pipeline is a `success`.

#### When every job is skipped

The pipeline is `skipped` then, and not a `success`, because nothing has been checked.
It ends at once if there was nothing to run from the start, and the answer to
`POST …/pipelines` and to a retry says so in `status`. A job that failed or was canceled
comes first: the pipeline is `failed` or `canceled`.

- A [branch rule](branch-protection.md#a-pipeline-that-ran-nothing) that asks for a
  green pipeline and names no checks does not accept it, and auto-merge stays pending.
- A rule that names its checks is judged by them, and an auto-merge that waits for one
  is tried again when the pipeline is over, whatever it came to.
- The [merge queue](features.md#merge-queue) fails the entry, with the reason, and
  goes on with the next one.
- The webhook `ci.status` is sent once with `"status": "skipped"`, and the metric
  `ci_pipelines_total` counts it under `status="skipped"`. Nobody is told of
  a failure.

### `environment`

The name of an environment **the repository already has**, 1–255 characters, no
control characters. If that environment is marked protected, the job waits for
an approval instead of running. The approval can be given once the stages before
it have finished; until then the pipeline page says what the job waits for, and
the API answers `409`. It waits for nothing else of its stage: the job can be
approved while others there run or wait, and runs once it has its own approval,
whatever other approvals the pipeline still waits for. The job reads that environment's
[secrets](#secrets-and-workload-identity), and its OIDC token names the
environment instead of the ref.

Environments are not created by naming them here. A name the repository has no
environment for is refused when the pipeline is triggered, naming the job, the
name it asked for and the environments the repository does have — because the
alternative is worse than a failed run: a mistyped `producton` would resolve to
no environment, find no protection there, and send the deploy its author gated
behind `production` straight to a runner.

An Actions workflow can also say where the job deployed to, with
[`environment.url`](gitea-actions.md#environment). This format has no key for it.

### `timeout_seconds`

Between `1` and `86400`. A value outside the range is refused with a message
naming the job and the bounds. Omit the key to take the instance's default.

The packing of an artifact and of a cache is part of that time, and so it ends when
the job is canceled. An artifact that is not packed when the time is over fails the
job. A cache is only not saved, and the job log says so.

### `tags`

Labels a runner must carry to pick the job up. An empty or missing list means
any runner may run it.

Matching them against a runner needs runners to match against, so what `tags`
does depends on how the instance runs CI:

- **External runners** (`ci.external_runners = true`) — the job waits for a
  runner registered for this repository whose labels cover every tag. A runner
  token is a hard one-repository capability; matching labels never let it cross
  that boundary. Tags no runner in the repository matches leave the job queued.
- **In-process runner** (the default) — CI runs inside the server, and what that
  runner answers to is `ci.runner_labels`:

  ```toml
  [ci]
  runner_labels = ["self-hosted", "ubuntu-latest", "ubuntu-24.04", "ubuntu-22.04", "ubuntu-20.04"]
  ```

  A tag the list covers is honoured by running the job here — that is what
  declaring the label means. A tag it does not cover is **refused by name**,
  saying which label was asked for, which ones this instance carries, and the
  three ways to fix it. An empty list answers to nothing, so every job that
  declares a label is refused.

The refusal arrives at one of two moments, and which one depends on who wrote
the key:

- A hand-written `tags:` is refused **when the pipeline is triggered**. Routing
  is the only thing that key is for, so a value this instance cannot honour is
  the author's mistake to see immediately — and with no external runners there
  is no second runner to queue for, so leaving the job pending would hang for
  ever with nothing saying why.
- A workflow's `runs-on:` is refused **by the runner, per job**. It is mandatory
  GitHub syntax that most workflows fill with boilerplate, so failing the whole
  trigger over one job would take that workflow's other jobs down with it. The
  pipeline is built, the jobs that this instance can run do run, and the one
  that asked for another machine fails with the refusal in its log.

> The default list claims the `ubuntu-*` spellings precisely because they are
> boilerplate rather than a routing decision. It claims nothing else — not even
> `linux` or `x64`, which would describe most servers truthfully: a default that
> differed between an x86 and an ARM build is one no shipped config could state.
> An instance whose workflows say `runs-on: [self-hosted, linux, x64]` adds
> those labels to `ci.runner_labels`, which is the machine saying what it is.

> A pipeline created while `ci.external_runners` was on keeps its tags in the
> job rows. If the setting is turned off and such a pipeline is retried, the
> trigger-time check is long behind it — the runner's own refusal is what stops
> those jobs from running here.

## The job log

A job's log is shown while the job runs, on both the embedded runner and an
external one, not only once it has ended. The live text is masked before it
is stored or sent to the job page, including a secret that the border of two
pieces of output cuts in half, and its base64 and percent-encoded forms —
base64 of a longer value the secret is part of, such as `user:password` in an
`Authorization: Basic` header, included. When
the job ends, the runner stores the whole log once more and the job page
reads it from the start: that log is the one the job keeps.

A job that runs as steps shows each step's output while the step runs, under a
line that names the step, `▶ step 2/5: Tests`. What a step asks to be masked with
`::add-mask::` is masked in the live text as well, from then on. A click on a
step shows the step's own log, which is there once the step has ended; until
then, and when the job was canceled in that step, it shows what the job's log
has of the step.

What a step asks to be masked is hidden in every log of the job in the same way,
encoded forms included, wherever in its output it asked. `%0A`, `%0D` and `%25`
in the value stand for a line feed, a carriage return and `%`, so
`::add-mask::first line%0Asecond line` asks for two lines. Of a value of several
lines, and of a secret of several lines, the whole and each line are masked, except
a line that is blank or, without the white space around it, shorter than four
bytes: a `}` of a JSON document would hide every `}` in the log. A value of one
line is masked however short it is; one that is white space only is not. A job may
ask for up to 1000 values of 32 KiB together. When it asks for more, it goes on, and neither the
live log nor the logs of its steps show what is printed from there on; a line
says why.

A job's log keeps up to 2 MiB, 1 MiB of each output stream in a job without steps
and 512 KiB of each in a step. Of a longer output the first and the last part are
kept, and a line between them says how many bytes are left out. The cut is made
where it goes through none of the job's secrets and of what it asked to be masked,
in any of the forms above: a secret is whole there, and masked, or left out. An
external runner does not know which of the job's variables are secrets, so there the
cut goes through the value of none, except the built-in ones and one longer than
64 KiB. Where there is no such place, or a job on an external runner has more than
2 MiB of variables, nothing is shown on that side.

An external runner sends at most 8 MiB of log, which only a job with several
services can reach. Of a longer one the end is kept, cut in the same way. What
`docker pull` prints about an image is not cut at all: past 1 MiB of one output
stream, only a line that says so is shown for it.

An external runner knows only the values it was given as variables. A secret that a
job reads elsewhere, from a file, a cache, an artifact or the output of another job,
may be cut in two there, and what is left of it is not masked. Ask for it to be
masked with `::add-mask::`.

A job that runs out of time, or is stopped because its runner stops hearing
from it or somebody cancels it, keeps what it had printed: the reason is added
on a line of its own at the end of the log. So does a step that reaches its own
`timeout-minutes`.

The live view never holds a job back. While its server is slow or out of reach, an
external runner keeps up to 2 MiB of what the job prints and sends it once the
server answers. `plombir-git-runner` 0.5.0 and older gives up after three attempts,
about two seconds, and the live log of a job that prints then stops without a word
until the job ends. Either way the whole log arrives at the end. An external runner sends the live log as numbered pieces
(`x-job-log-seq`), so a piece it sends again after a lost answer is written
once. When its live log ends before the job does, the piece that says why has
`x-job-log-cut: true` as well: it does not follow the text before it, and the server
drops the end of that text where it may be the first half of a secret. A server of
v0.4.6 or older does not know this header and shows that end.

The live log of one attempt takes at most 8 MiB. It also ends when a piece comes to
a server that did not take the one before it: after a restart or an upgrade in the
middle of the job, or on another server of the same instance. That server cannot
tell whether the piece begins in the middle of a secret, so it does not show it.
It ends as well when a job prints faster than the server takes it, or while the
server is away, with more than 2 MiB waiting. Each time the last line says why, the job goes on, and the whole log is there when
it ends. With several servers, send all requests of one runner to the same one, and
live logs do not end early.

### A job that is interrupted

A job whose server is stopped or killed in the middle runs again from the
start, on the same job page. What it had printed stays: the job's log keeps the
text of the interrupted attempt where it was, followed by the logs of those steps
the text does not show whole, and a line that says the attempt was interrupted, and the next attempt writes
after that. All interrupted attempts of one job keep at most 8 MiB together,
headings included. A log that reaches the limit ends with a line that says so,
and nothing of a later interrupted attempt is added to it. An attempt that a server
of v0.4.6 or older put back in the queue before the upgrade is kept in the same way.

The embedded runner never runs a job beside itself. It works on a pipeline
under a file lock, `<repository root>/.locks/pipeline-<id>.lock`, and whatever
works in the pipeline's workspace keeps that lock: the processes of a job that
runs on the host, the `git` that checks the sources out, and the Docker client
that starts a container. So after `kill -9` of the server the next one leaves
the pipeline alone while any of them is still working, and goes on with it within
a minute or so of its end. The server's log says that a pipeline is still being
executed. To have it sooner, find who holds the lock and end those processes:

```sh
fuser -v <repository root>/.locks/pipeline-<id>.lock
```

A daemon that a job started and left running holds the lock too, for as long as
it lives. Do not delete the lock file: a lock belongs to the file, and the next
server would lock a new one beside the job that is still working.

A container belongs to the Docker daemon and outlives the server too. Its ID is
written to `_ci_workspaces/<repository id>/<pipeline id>.containers` under the
repository root before it starts; if that cannot be done, or the daemon does not
say who it is, the container is not started and the job fails with the reason.
The next server removes the containers it finds there before it touches the
workspace. When it cannot show that they are gone, the pipeline waits: the interrupted job
stays `running`, so that no other runner is given it, and its log says why below
what it had printed. The server asks again every minute, and puts the job back in
the queue once the containers are gone. The same is done where jobs have run on
external runners since (`external_runners = true`), about ten minutes after the
last word about the job. The reason in its log is such a word, so the second try
follows ten minutes after the first, and only then one every minute. That is so
when Docker does not answer, and when the containers were started by another
daemon: a server on another host with the same storage, for one. A daemon is
told by its ID; one that has none, such as Podman, by the address in the Docker
context or `DOCKER_HOST`, the name of this machine, and its `/etc/machine-id`.
Without that file, which a server in a container has only when its host's is
mounted into it (`-v /etc/machine-id:/etc/machine-id:ro`), such a daemon is
known until the next reboot. One without an ID and an address is never taken for
the same. If the containers are gone for good, delete the `.containers` file and
the pipeline goes on. The containers of a pipeline that was canceled in the
meantime are removed as well, at the start of the server or within a minute or
so, also with `external_runners = true`.

The workspace of a pipeline that has finished, `_ci_workspaces/<repository
id>/<pipeline id>`, goes at the next start of the server if the one before was
killed, and a running server tries again every six hours. It stays while the lock is held, while a process works in it, and while
its `.containers` file is there. What cannot be deleted, such as files a
container wrote as root, is said once in the server's log.

On a file system without file locks only one server may run, and a pipeline
interrupted there is not continued: cancel it and start it again.

A job on an external runner outlives a restart of the server. When the runner
itself is killed in the middle, the job ends as `failed` with the reason in its
log and is not run again by itself: see
[When a runner loses a job](runner.md#when-a-runner-loses-a-job).

Upgrade the server before its runners. A server of v0.4.6 or older puts the job of
a runner it no longer hears of back in the queue after about two minutes, whatever
the version of the runner, so a deploy may run twice there. Upgrade the runners
right after the server: one of v0.4.6 or older cuts a long log itself, wherever the
limit falls, and a part of a secret may stay beside the cut, which a newer server
cannot tell from other text.

## Secrets and workload identity

Secrets are configured per repository under **Settings → CI secrets**. Each one
is stored encrypted at rest, injected into a job's environment, and masked in
the stored job log.

A secret is either **repository-wide** or scoped to one **environment** of the
repository:

- A repository-wide secret reaches every job.
- An environment's secret reaches only a job that declares that environment
  with [`environment:`](#environment), and, when the environment is
  protected, only after an approval has released the job to a runner. A job
  that declares no environment reads no environment's secrets, whichever
  branch or pull request it runs from, and a `staging` job never sees
  `production`'s.
- The same name can be set once per scope. Where a job reads both scopes and
  both set a name, it gets the **environment's** value: a production deploy
  receives production's `DEPLOY_TOKEN`, never the repository-wide one.

An environment's secrets are only as strong as its protection. On an
unprotected environment, any branch that can trigger a pipeline can declare
the environment and read them; put deploy credentials behind a protected one.
Deleting an environment deletes its secrets, and the audit entry for the
deletion lists their names.

### OIDC tokens

A job also receives `CI_OIDC_TOKEN_URL` beside `CI_JOB_TOKEN`; an agent run's
job gets neither, and a job token that names one is refused.
`GET <CI_OIDC_TOKEN_URL>?audience=<audience>` with
`Authorization: Bearer $CI_JOB_TOKEN` answers a short-lived, Ed25519-signed JWT
that a cloud provider's OIDC federation verifies against the instance's public
keys at `/api/v1/ci/oidc/jwks`, with no shared secret. The token is bound to the
running job: a finished job, a retried pipeline or a stale job token is refused.

| Claim | Value |
|-------|-------|
| `iss` | The instance's OIDC issuer (`…/api/v1/ci/oidc`) |
| `aud` | The requested audience |
| `sub` | `repo:<owner>/<name>:environment:<env>` for a job with an environment, `repo:<owner>/<name>:ref:<ref>` otherwise |
| `repository` / `repository_id` / `repository_owner` | `owner/name`, the numeric repository id, the owner |
| `ref` / `ref_type` / `sha` | The full ref, its kind (`branch`, `tag`, `pull_request`, `unknown`), the commit |
| `environment` | The job's environment; absent for a job without one |
| `pipeline_id` / `job_id` | The pipeline and the job |
| `actor` | The account that triggered the pipeline; absent when none did |

Write the trust policy on the cloud side like this:

- **Match the whole `sub`, not a prefix.** The environment name is copied into
  the subject as it is, so `…:environment:production` is also the start of
  `…:environment:production-eu`.
- **Also require `repository_id`.** `owner/name` is a name, and names are
  reused: after a rename or a transfer, or when a deleted repository's name is
  created again, a different repository produces the same subject. The numeric
  id is never reused.
- **Give a production role to a protected environment only**, for example
  `sub = repo:acme/app:environment:production` together with
  `repository_id = 42`, where `production` is **protected** with required
  approvals. An unprotected environment can be declared from any branch.
- A pull request's ref is `refs/pull/<n>/head`, so it can never produce
  `repo:acme/app:ref:refs/heads/main`.

> Until this release the subject was `repo:<repository id>:pipeline:<id>:job:<id>`,
> which only let a policy trust `repo:<id>:*`: every branch and every pull
> request. Policies written for that format no longer match and the exchange
> with the cloud provider fails until they are updated; see the changelog.

## Matrix

`matrix` turns one job declaration into one run per combination of the values —
the Cartesian product of every dimension:

```yaml
stages:
  - test

test:
  stage: test
  image: rust:1.75
  script:
    - cargo test --features "$MATRIX_FEATURES"
  matrix:
    os:
      - linux
      - macos
    features:
      - default
      - all-features
```

- Each variant is named after the job plus its coordinates, e.g.
  `test [features=default, os=linux]`.
- The variants run and are shown in the order of the file, the last dimension
  changing fastest; the names list the coordinates by the alphabet.
- Each dimension is exported to the script upper-cased and prefixed:
  `MATRIX_OS`, `MATRIX_FEATURES`; a `-` in the key becomes `_`, so
  `node-version` is `MATRIX_NODE_VERSION`. The job's own `variables` are present
  too.
- The product is capped at **256 variants**, and a dimension with an empty list
  is refused — both name the job in the error.
- A pipeline has at most **1024 jobs**, every variant counted, and its jobs are
  stored in at most 32 MiB, everything a job says counted once for each variant.

## Cache

`cache` carries directories from one run of a job to the next:

```yaml
stages:
  - build

build:
  stage: build
  image: rust:1.75
  script:
    - cargo build
  cache:
    key: cargo-${CI_REF}
    paths:
      - target
      - .cargo/registry
```

| Key | Type | Meaning |
|-----|------|---------|
| `key` | string | Cache identity. Runs that resolve to the same key share an archive. |
| `paths` | list of strings | Files and directories to save, relative to the workspace, or [patterns](#paths-and-patterns). |

- `key` may reference the job's environment as `$NAME` or `${NAME}`, which is
  how you get one cache per branch (`cargo-${CI_REF}`) instead of one shared by
  every ref. Both spellings give the same key. `$NAME` reads the longest name it
  can, as in a shell, so write `${NAME}` before a letter, a digit or `_`. A name
  the job does not have stays as written, and a value is not searched for
  references of its own. After substitution the key must be 1–512 bytes.
- `paths` takes 1–64 entries. Each must stay inside the workspace: an absolute
  path or one containing `..` is refused.
- A cache with nothing in it is not saved, and the job log says so. One that an
  earlier version stored counts as a miss.
- A cache miss, a failed restore or a failed save **never** fails the job — the
  reason is appended to the job log and the run continues without the cache.

### Paths and patterns

An entry of `paths`, of a cache and of an [artifact](#artifacts) alike, is a path
or a pattern. What it names is taken with everything under it.

| Written | Names |
|---------|-------|
| `*` | Any characters of one name, a leading `.` included |
| `?` | One character of a name |
| `[a-z]`, `[!a-z]` | One character that is, or is not, one of these |
| `**` | Any number of directories, none included |
| `\*` | The character itself |
| `!path` | Leaves out what the entries before it name. The last entry that names a file decides. |
| `~/path` | `path` in the job's home, which is its workspace. In a container the `HOME` of such a job is `/workspace` instead of `/tmp`. |
| `# text` | Nothing: a comment |

```yaml
stages:
  - build

build:
  stage: build
  script:
    - make dist
  artifacts:
    paths:
      - dist/*.whl
      - "**/reports"
      - "!**/*.tmp"
```

- A pattern that is the exact path of a file or a directory, such as
  `app/[slug]`, is that path.
- A pattern is not looked for through symlinks. A symlink that it names is kept as
  one.
- `~` needs the name of a file or a directory after it: `~` alone and `~/*` are
  refused. It is known before the job starts, so a `~` in a variable that a step
  sets does not change the `HOME` of a container.
- A pattern has at most 1024 bytes and 32 names between its `/`. One set of `paths`
  is held against at most a million files and directories, and against fewer when it
  has many long patterns. Past that nothing is kept, and the job log says so: name
  the directory that the files are in.
- Patterns and `!` need a runner on Linux or another Unix. One on Windows takes paths
  only: with a pattern among them it keeps nothing, and the job log says why.
- An external runner has to be of this version or newer. An older one takes a
  pattern and `~` for the name of a file.

## Artifacts

`cache` is the engine's own bookkeeping; `artifacts` is what a **person**
downloads afterwards. The declared paths are packed into one `tar` archive and
published against the job, where the pipeline page lists them:

```yaml
stages:
  - build

build:
  stage: build
  image: rust:1.75
  script:
    - cargo build --release
  artifacts:
    name: plombir-git-linux
    paths:
      - target/release/plombir-git
      - target/release/plombir-git-runner
```

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | Name the archive is stored and downloaded under. Defaults to the job's own name. |
| `paths` | list of strings | Files and directories to pack, relative to the workspace, or [patterns](#paths-and-patterns). |

- `name` takes 1–100 characters and only ASCII letters, digits, `.`, `-` and
  `_`. Anything else is refused at trigger time rather than stripped, so the
  name you write is the name you download. No suffix is added: the download is
  the `tar` archive under exactly that name, so write `name: plombir-git.tar`
  yourself if you want the file to arrive with one.
- `paths` takes 1–64 entries. Each must stay inside the workspace: an absolute
  path or one containing `..` is refused.
- **Only a job that succeeded publishes.** A failed run's output is a partial
  build, and publishing it under the name a green run uses would hand whoever
  downloads it something broken with nothing saying so.
- If there is **no file** at any of the declared paths when the job finishes, nothing is
  published and the reason is appended to the job log. An empty archive is not
  published: it would show an artifact on the pipeline whose emptiness is only
  discovered by whoever unpacks it.
- A file with several names (hard links) is in the archive once, and `tar` makes the
  links again. To unpack a single one of the other names, unpack the file it is a link
  to as well: `tar -tvf` shows which one that is.
- An archive past the limit on [what a job leaves](#how-large-what-a-job-leaves-may-be)
  fails the job, and neither it nor the job's cache is kept. So does one that is not
  packed before the [time of the job](#timeout_seconds) is over.
- Any other failed publication does **not** fail the job — the script has already run
  and its exit code is the answer — but, unlike a cache failure, the reason
  always reaches the job log, because a missing artifact is usually the point of
  the job.
- How long an artifact is kept is the repository's own setting
  (`artifact_retention_days` under **Settings → Retention**), not the workflow's.
- One artifact per job. Two jobs may publish under the same `name`; each
  artifact belongs to the job that produced it.

## How long logs are kept

Logs are kept for good unless somebody says otherwise. There are two places to do
that, with 1 to 3650 days each:

- **Settings → CI retention** of the repository, for whoever administers it, beside
  the lifetimes of artifacts and caches (`log_retention_days` of
  `PUT /api/v1/repos/{owner}/{name}/actions/retention`).
- `log_retention_days` under `[ci]` in the configuration of the server, for every
  repository that has not chosen for itself. The choice of the repository wins,
  whether it is shorter or longer.

The days count from the end of the job. Once an hour, and when somebody presses
**Clean expired storage now**, the logs of the jobs that ended before that are
deleted together with those of their steps; a new setting holds for the logs that
are there already. The job, its result and its artifacts stay. A job that runs or
waits keeps its log however old it is.

The page of the job says when its log was deleted, and the API answers
`log_removed_at` with the job, its log and the logs of its steps. A job that never
had a log has no such field.

What a runner sends for a job after its log was deleted is refused with `409`. Each
change of the setting is in the audit log as `repo.set_ci_retention`, with what it was
before, and each press of the button as `repo.clean_ci_storage`, with what it deleted,
also if it failed (`failed`) after that.

The first time there can be many logs to delete, and that takes minutes. If the page
stops waiting for the button, or the server is restarted, the next hourly pass goes
on with what is left. A database does not give the space back to the disk at once: it
writes new rows into it.

## Concurrency

```yaml
concurrency:
  group: deploy-${{ branch }}
  cancel_in_progress: true

stages:
  - deploy

deploy:
  stage: deploy
  image: alpine:3.20
  script:
    - ./scripts/deploy.sh
```

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `group` | string | — | The group this pipeline joins. **Required** when the block is present. |
| `cancel_in_progress` | bool | `false` | Cancel the running pipeline of the group instead of waiting for it. |

- `group` may use `${{ ref }}` (the full ref) and `${{ branch }}` (the short
  branch name). The Actions spellings `${{ github.ref }}`,
  `${{ github.ref_name }}`, `${{ github.workflow }}`, `${{ github.sha }}`,
  `${{ github.event_name }}`, `${{ github.repository }}` and
  `${{ github.repository_owner }}` are understood as well.
- A group that still contains an unresolved `${{ … }}` after expansion is
  **refused**. Left alone it would be one literal group shared by every ref of
  the repository, which under `cancel_in_progress` is a standing order to cancel
  whatever else is running.
- An empty group is **refused** as well: every pipeline without a name for its
  group would share that one.
- A group is compared without regard to case: `Deploy` and `deploy` are one.
- With `cancel_in_progress: false`, a pipeline triggered while the group is busy
  is created and waits, `pending`, until the one before it has finished. Its page
  names the pipeline it waits for. One pipeline waits at most: a newer one takes
  the place of the one that waited, which is `canceled` with the reason in the
  log of its jobs. A job of an Actions workflow may be
  [in a group by itself](gitea-actions.md#the-group-of-a-job), and the names are the
  same ones.
- Newer is the commit, not the moment. If the server comes to an older commit of a
  branch, a tag or a pull request only when the pipeline of a newer one is in the group,
  that pipeline stays, and the one of the older commit is `canceled` with the reason in
  the log of its jobs. Only a pipeline of the same event counts: a push does not make up
  for a scheduled run, nor does another entry of the schedule. A run that a person starts
  or retries takes its place whatever its commit is. The same goes for a job that is in a
  group by itself, when its turn to join comes.
- A group is also busy while a registered runner stops a job of a canceled
  pipeline, or one that `fail-fast` canceled. The runner hears of it within
  fifteen seconds and reports when the job has stopped; a job in Docker has when
  its container is gone. If no report comes, the group is free five minutes after
  the cancellation: the runner was killed, is older than this check, or cannot
  remove the container, and the job may still be at work then. Time in which the
  server was stopped or could not reach its database does not count.
- The embedded runner also waits until what a canceled pipeline of the group
  started has stopped: a job that is canceled while it runs is stopped within
  half a minute, and one whose server was killed may have left a container or a
  process behind. Containers it stops itself. The first waiting job says in its
  log what it waits for; [A job that is interrupted](#a-job-that-is-interrupted)
  says what to do about it.
- A pipeline that stopped at a `manual` job or an approval still holds its group, and
  so does a job of an Actions workflow that waits for an approval in a group of its own.
  Run the job, or cancel the pipeline, to let the next one start.

## How many pipelines one push starts

One push starts at most 100 pipelines. Those of the open pull requests from the
branches it moves count with its own. When there would be more, the default branch
comes first, then the branches that require status checks together with the heads of
open pull requests into such branches, then the other protected branches, then the
rest in the order they were pushed.

The push itself is accepted whole. Who got no pipeline can be seen:

- An open pull request gets a failed pipeline, `Too many pipelines in one push`, for
  each one it goes without: its own when a workflow is for `pull_request`, and that of
  its branch when one is for `push`. So it does not pass on the pipeline of another ref
  at its commit. Retry the failed pipeline to run the checks. One that is opened later
  gets that of its branch when it is opened.
- One failed entry of the same name on the pipelines page says how many branches, tags
  and pull requests were to start a pipeline and did not, and names the first 20. It
  belongs to no commit (`commit_sha` is all zeros), is no status check of any, and
  cannot be retried.

The author of the first of these pull requests is notified, not those of all.

Whether a branch or a tag without an open pull request was to start a pipeline is looked
up 200 times past the limit. After that they are only counted.

A later push to a branch starts its pipeline, and where the configuration allows a
manual run, so does the pipelines page.

## When the file is wrong

Every rule above is checked when the pipeline is triggered, and every refusal is
reported as a client error naming the job and the rule — `push` output, the API
response and the UI all show the same text. A configuration that parses but
declares something unrunnable never produces a half-built pipeline: the whole
graph is written in one transaction, or nothing is.

That includes a job whose `stage:` is missing from `stages:`, which is refused
by name rather than dropped from the graph — see the note under
[Top level](#top-level).
