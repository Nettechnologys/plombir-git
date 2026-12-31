# Gitea Actions workflows — the supported subset

Plombir Git reads `.gitea/workflows/*.yml` in the Gitea/GitHub Actions format —
or `.forgejo/workflows/*.yml` and `.github/workflows/*.yml`, in the order below — and
implements a **subset** of it. This page is that subset's boundary.

Reaching for GitHub's own documentation instead will mislead you, which is why
this page exists rather than a link. There is no Actions runtime here: a job is
a list of steps the runner executes in a checkout of your repository, so the
parts of Actions that are *the runtime* — JavaScript and Docker actions — have
nothing to map onto and are refused. Composite actions are written into the job
as steps when the workflow is read; see [Actions](#actions). Steps, their
outputs, the outputs one job hands to the jobs that need it and service
containers are implemented by the runner itself; see [Steps](#steps),
[Outputs](#outputs) and [Services](#services).

**Refusals are loud and whole-file.** Every block below carries a closed schema.
An unknown key, a trigger that is no event, an action this engine does not implement
— any one of them refuses the file with a message naming it, the job and
the key. You never get a pipeline that ran a shortened version of your workflow.

**A refused file refuses nothing else.** Each file is judged on its own, as on
GitHub. In the pipeline of the event a refused one is a failed job called
`CI configuration: release.yml`, whose log has the reason; the jobs of the other
files run as if it were not there, and the pipeline fails.

- A file whose YAML or whose `on:` cannot be read is shown for every push, pull
  request, merge group and manual run, since what it is for cannot be told. A
  scheduled run shows no file but its own. Any other refused file is shown for its
  own events.
- None of its jobs are in the pipeline, so a
  [required check](branch-protection.md) with the name of one stays unmet.
- When no other file has a job for the event, the whole pipeline is the refusal: one
  failed job called `CI configuration`. A manual run answers with the reasons instead.
- A file for events that only GitHub has is not refused: see
  [below](#events-github-has-and-plombir-git-does-not).
- Files that contradict each other are still refused together: two different
  `concurrency:` blocks, or two declarations of one `workflow_dispatch` input.
- Two files that differ in `.yml` and `.yaml` alone have the same job names, so the
  second one is refused.

**Which directory.** The first of `.forgejo/workflows/`, `.gitea/workflows/` and
`.github/workflows/` the commit has is read — the order Forgejo uses, and
Gitea's with Forgejo's own directory in front. They are never merged: a
repository brought over from Forgejo or GitHub runs its workflows as they are,
and one that has several runs only the first, so a workflow kept for GitHub's
own runners does not start here as well. The first directory counts by being
there, even when nothing in it is triggered by the event. Below, "the workflow
directory" is whichever one the commit is read from.

**Which format wins.** The workflow directory is tried first. The native
[`.plombir-git-ci.yml`](ci.md) is used when this directory is absent at the commit
being built, or when no workflow in it is triggered by the event, if its own
[`on`](ci.md#on) lets that start it — and when
there is no native file either, an automatic event (a push, a pull request, a
merge group) publishes no pipeline at all rather than a red one. The native
format is also the supported escape hatch for anything on this page marked
unsupported.

**Source budgets.** Plombir Git retains every workflow source from the immutable
commit while it resolves repository-local reusable workflows. The engine
therefore refuses a file past the first of these limits, and the whole set before
loading the file that crosses one of the other two; the error names that file:

<!-- inventory: actions-workflow-source-limits -->

```text
per-file-bytes=1048576
total-bytes=16777216
file-count=256
```

What they are read into is bounded as well, all the workflow files of one event
together. A pipeline has at most 1024 jobs, counting those that calls of
reusable workflows bring and every variant of a matrix. Reading `vars.*`,
`inputs.*` and `env.*`, the inputs of actions and the calls may add at most
32 MiB of text to what the files hold, and the jobs are stored in at most
32 MiB, everything a job says counted once for each variant of its matrix. A
variable, an input, a secret or a name under `needs:` that is copied into a job
or a step counts as its text and 64 bytes. One
script has at most 4 MiB once its `env.*` is read. The file in which a run goes past
any of them is refused with the limit, what the run came to and the job where it did,
and the files after it have half of what was left before it. A matrix
that reads the output of a job is counted when that job is done, together with
the jobs the pipeline has by then, and fails alone.

## A complete example

Every root key, and most of what a job can say:

```yaml
name: CI

on:
  push:
    branches:
      - main
    paths:
      - src/**
  pull_request:
  merge_group:
  workflow_dispatch:
    inputs:
      target:
        description: Where to deploy
        type: choice
        required: true
        options:
          - staging
          - production
      verbose:
        description: Print more
        type: boolean
        default: false
      retries:
        type: number
        default: 2

concurrency:
  group: ci-${{ github.ref }}
  cancel-in-progress: true

env:
  CARGO_TERM_COLOR: always

defaults:
  run:
    working-directory: server

jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
      env:
        RUSTFLAGS: -D warnings
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: actions/cache@v4
        with:
          path: target
          key: cargo-${{ github.ref }}
      - name: Build
        run: cargo build --locked --release
        env:
          PROFILE: release
      - name: Package
        working-directory: dist
        run: tar czf app.tgz .

  test:
    needs: build
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
    strategy:
      matrix:
        features:
          - default
          - all-features
    timeout-minutes: 30
    continue-on-error: false
    steps:
      - run: cargo test --features ${{ matrix.features }}

  deploy:
    needs: [build, test]
    if: github.ref == 'refs/heads/main'
    runs-on: ubuntu-latest
    environment: production
    container:
      image: alpine:3.20
    steps:
      - if: github.event_name == 'workflow_dispatch'
        run: ./deploy.sh ${{ inputs.target }}
```

## Root keys

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | Workflow label. Defaults to the file name. |
| `run-name` | string | What a run is shown under in the pipeline list. See [Run name](#run-name). |
| `on` | string, list or mapping | The events that trigger it. **Required.** |
| `jobs` | mapping | The jobs, keyed by id. **Required.** |
| `concurrency` | string or block | Pipelines of one group run one at a time. See [Concurrency](#concurrency). |
| `env` | map string→string | Variables every job inherits. |
| `defaults` | block | `run:` defaults every job inherits. See [Defaults](#defaults). |
| `permissions` | `read-all`, `write-all` or map scope→level | What every job's `CI_JOB_TOKEN` may do. See [Permissions](#permissions). |

Anything else at the root is an unknown key and fails the file.

### Run name

`run-name:` names the run in the pipeline list and in the pipeline's API
(`run_name`) instead of its commit, as GitHub shows it in the list of runs:

```yaml
name: Deploy
run-name: Deploy ${{ inputs.target }} from ${{ github.ref_name }}
on:
  workflow_dispatch:
    inputs:
      target:
        type: choice
        options: [staging, production]
jobs:
  deploy:
    steps:
      - run: ./deploy.sh ${{ inputs.target }}
```

It is rendered once, when the run starts, and may read `github.ref`,
`github.ref_name`, `github.sha`, `github.event_name`, `github.repository`,
`github.repository_owner`, `inputs.*` and `github.event.inputs.*`. An input the
run was not given — the workflow ran on `push`, not by hand — is `''`, as on
GitHub; a name that renders empty leaves the run unnamed. Anything else is
refused by key and expression when the file is read: `matrix.*` (a run has no
matrix variant, only its jobs do), `github.actor`, `secrets.*`, and an input
neither `workflow_dispatch` nor `workflow_call` declares.

Every workflow one event triggers runs as one pipeline here, so the pipeline is
named by each of them in file order — `Deploy staging · CI` — a workflow without
`run-name:` standing under its `name:` (or file name). A pipeline none of them
names keeps no name. The `run-name:` of a reusable workflow is ignored, as on
GitHub: a called workflow is part of its caller's run.

The workflows stay apart inside it, as separate runs do on GitHub: a failure in
one file skips nothing of another. The files are run one after the other, so a
job waiting for an approval in one holds back the files after it. The jobs of
every file but the first carry `when_condition: always` for this; a job is still
skipped after a failure of a job it [needs](#jobs).

## `on:` — triggers

Three spellings, all accepted — a bare event name, a list of them, or a mapping
that carries filters:

```yaml
name: Lint
on: push
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: make lint
```

```yaml
name: Lint
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: make lint
```

```yaml
name: Lint
on:
  push:
    branches:
      - main
  pull_request:
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: make lint
```

### Which events actually run something

| Trigger | Emitted by |
|---------|------------|
| `push` | A push to the repository. |
| `pull_request` | A pull request opened, updated or reopened. |
| `merge_group` | The merge queue's speculative merge. |
| `release` | A release published directly or transitioned from draft to published. See [Release runs](#release-runs). |
| `workflow_dispatch` | The Run button, or the API. |
| `schedule` | A tick of one of its `- cron:` entries. See [Scheduled runs](#scheduled-runs). |
| `workflow_call` | Nothing — it declares the file *callable* by another workflow. See [Reusable workflows](#reusable-workflows). |

A name that is no event at all is refused by the name you wrote, with that list in
the message:

<!-- example: refused -->
```yaml
name: Lint
on: [pusj]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: make lint
```

Refusing beats accepting here. A workflow declaring an event nobody emits parses
perfectly and then never runs, and "my CI is silent" is a much worse thing to
debug than a named error at push time.

### Release runs

`on: release` runs when a release is published — either directly (`POST /releases`
with `is_draft: false`) or when a draft transitions to published (`PATCH
/releases/{id}` with `is_draft: false`). Saving a draft, editing an already
published release, deleting a release, and importing releases do not trigger it.

```yaml
name: Publish
on:
  release:
    types: [published]
jobs:
  publish:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: make publish
```

- **Activity types.** GitHub defines seven `release` types: `published`,
  `unpublished`, `created`, `edited`, `deleted`, `prereleased` and `released`.
  Plombir Git accepts bare `on: release` and any non-empty subset of
  `published`, `created`, `released` and `prereleased`, firing once per
  publication:
  - direct non-prerelease publish matches `published`, `created` and `released`;
  - direct pre-release publish matches `published`, `created` and `prereleased`;
  - draft → published (non-prerelease) matches `published` and `released`;
  - draft → published (pre-release) matches `published` only.
  Unpublishing a release back to draft (`is_draft: true`) and publishing it
  again (`is_draft: false`) triggers `on: release` again, as on GitHub.
  Each matched workflow sees `github.event.action` (and `event.json`'s `action`)
  set to the first type in its `types:` list that matched — or `published` for
  bare `on: release`. `unpublished`, `edited` and `deleted` are refused by name,
  and ref/path filter keys (`branches`, `tags`, `paths`) are refused under
  `release:`.
- **Commit, ref, permissions and secrets.** The workflow is read from the commit
  the release's tag points to (peeling annotated tags to their commit), with
  `GITHUB_SHA` set to that commit and `GITHUB_REF` set to `refs/tags/<tag>`.
  Publishing a release enforces the same write permissions, tag-protection rules
  and token ref scope as pushing the tag, and the run receives the same
  repository secrets as a tag push.
- **Two events when creating a tag.** Publishing a release whose tag did not yet
  exist creates the tag and emits both a `push` event for the tag and a `release`
  event — two separate events, as on GitHub.

### Events GitHub has and Plombir Git does not

GitHub starts a workflow for many more events: `issues`, `deployment`,
`workflow_run`, `pull_request_target`, `repository_dispatch` and the others of
[its list](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows).
Nothing here emits them, and a file that names one is no mistake:

```yaml
name: Publish
on:
  push:
    tags:
      - 'v*'
  deployment:
    types: [created]
  pull_request_target:
    branches:
      - main
jobs:
  publish:
    runs-on: ubuntu-latest
    steps:
      - run: make publish
```

- A file that names other events too runs for those. What it says of the ones without
  a source — `types:`, `branches:` — is not read.
- A file that names no other never runs, and the rest of it is not checked.
- Either way the pipeline has a skipped job called `CI configuration: publish.yml`,
  whose log names the events. It does not fail the pipeline. A file that names no other
  event has it beside the jobs of the other files, whatever started them.
- Such files alone make no pipeline. The form of a manual run on the pipelines page
  says of each why it does not run.
- A [required check](branch-protection.md) with the name of a job that did not run
  stays unmet.

### Scheduled runs

`on: schedule` runs the workflow at each tick of one of its `- cron:` entries:

```yaml
name: Nightly
on:
  schedule:
    - cron: '0 3 * * *'
    - cron: '30 12 * * MON-FRI'
      timezone: Europe/Prague
jobs:
  audit:
    runs-on: ubuntu-latest
    steps:
      - if: github.event.schedule == '0 3 * * *'
        run: cargo audit
      - run: echo "fired by ${{ github.event.schedule }}"
```

- **The dialect is GitHub's.** Five fields — minute, hour, day of month, month,
  day of week — each a list of `*`, values, ranges and `/steps`, with month and
  weekday names (`JAN`, `MON`) accepted in any case. A day of month and a day of
  week both written without `*` match on *either*: `0 0 1 * MON` is the 1st and
  every Monday. `N/step` without a range reads as `N-<max>/step`, as Gitea reads
  it. Refused by name: the `@daily` family (GitHub does not accept it either), a
  sixth field, values out of range, an entry key other than `cron` and `timezone`, an
  entry longer than 255 bytes with its time zone, and a schedule that can never fire (`0 0 30 2 *`).
- **Times are UTC, or those of the entry's `timezone`,** a name of the IANA time zone
  database such as `Europe/Prague`, in upper or lower case. Any other text there, an empty one too, is refused
  with the key and the text. The rules of the zones are those the server was built with.
  - *The clock is put forward:* an entry whose time is skipped fires at the moment the
    clock changes, as on GitHub: `30 2 * * *` runs at 3:00 that night. It runs once,
    however many of its times were skipped.
  - *The clock is put back:* an hour comes twice. GitHub does not document what it does.
    Here an entry with an hour of its own (`30 1 * * *`) runs the first time only, and
    one whose hour begins with `*` (`30 * * * *`) runs both times.
- **The schedule is the default branch's.** Entries on any other branch schedule
  nothing, and neither do a pull mirror's: its workflows are its upstream's,
  which is also why a mirror sync runs no `push` pipeline. A push to the default branch that adds, changes or removes an entry
  takes effect at the next minute; the run builds the default branch's tip,
  with `github.ref` the branch and `github.event_name` `schedule`.
- **One tick, one run.** Each entry of each file keeps the last tick it ran in
  the database, and a tick is run by whoever moves that record past it in one
  conditional write — a restart cannot run a tick twice, nor can two replicas.
  Two files with the same cron are two runs, each with only its own jobs.
- **Missed ticks are not caught up.** A server that was down through several
  ticks runs one of them when it comes back, as GitHub does.
- **A new entry waits for its next tick.** A `0 3 * * *` pushed at 15:00 first
  runs at the next 03:00, not straight away.
- **There is a floor on frequency.** No entry runs more often than every
  `[ci] schedule_min_interval_minutes` (five by default, GitHub's floor):
  `* * * * *` runs every fifth minute.
- **`github.event.schedule`** is the entry that fired, spelled as the file spells
  it — in a condition, and as `${CI_EVENT_SCHEDULE}` in a `run:`.
- **A run that cannot be built is still a run.** When the tick's configuration is
  refused, a failed `schedule` pipeline says why; retrying it replays the same
  entry of the same file.

A bare `on: schedule` — or `schedule` inside a list — names the event without
any entry to say when, and is refused:

<!-- example: refused -->
```yaml
name: Nightly
on: [push, schedule]
jobs:
  audit:
    runs-on: ubuntu-latest
    steps:
      - run: cargo audit
```

### Event filters

Six keys, on any of the event mappings, each a list of patterns or a single one
(`branches: main`):

```yaml
on:
  push:
    branches:
      - main
      - release/*
    branches-ignore:
      - wip/*
    tags:
      - v*
    tags-ignore:
      - v*-rc*
    paths:
      - src/**
      - Cargo.toml
    paths-ignore:
      - docs/**
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: make check
```

The first four keys come in two halves, and each half is about one **kind** of
ref: `branches` / `branches-ignore` are asked only about `refs/heads/…`, `tags` /
`tags-ignore` only about `refs/tags/…`. Which half you write is therefore also a
statement about what the workflow is *for*:

- Neither half — every push runs it, branch or tag alike.
- Only the branch half — a tag push does not run it, whatever the patterns say.
  `branches: ['**']` is every branch, not every ref.
- Only the tag half — a branch push does not run it. `tags-ignore: [v*-rc*]` on
  its own is a workflow about tags that skips release candidates, not a workflow
  about everything.
- Both halves — one of them matching is enough: `branches: [main]` together with
  `tags: [v*]` runs on `main` and on `v1.0.0`.

`paths` / `paths-ignore` are not a third ref half. They narrow branch pushes and
pull-request-shaped events, so those workflows run only when the ref and changed
paths agree. A tag push is the deliberate exception: the Actions dialect treats
both path filters as satisfied without computing a diff, leaving `tags` /
`tags-ignore` (when declared) to decide whether the workflow runs.

For a push to a branch that is there, “changed paths” means everything between its
old tip and the new one. For a push that creates a branch it means everything since
the branch left the default branch, not merely the last commit. A new branch that has
nothing in common with the default branch, or is at a commit the default branch has,
is asked for the changes of that one commit against its first parent, and so is the
first push of the default branch itself.

For `pull_request`, “changed paths” means the pull request's net diff from the
merge base of its target branch through its current head — not merely the last
commit. For `merge_group`, the candidate is already a speculative merge commit,
so its changed paths are read against that commit's first parent (the base tip).
An event that changes more paths than the server compares (200 000, see
[Large changes](features.md#large-changes)) runs the workflow whatever its path
filters say.

Anything else under an event — `branches_ignore` with an underscore, a
misspelling, or `types:` on a trigger that does not accept it — is refused with
the supported keys listed.

`pull_request` also accepts `types:` (a string or non-empty list) choosing any
subset of `opened`, `synchronize`, `reopened` and `ready_for_review`. When
`types:` is omitted, the default set is `opened`, `synchronize` and `reopened`
— `ready_for_review` (emitted when a draft PR is marked ready for review) runs
only when opted into via `types:`, matching GitHub. When narrowed (for example
`types: [opened, reopened]`), the omitted activity types do not trigger the
workflow; note that if branch protection requires status checks on the target
branch and a workflow omits `synchronize` (or `opened`), new commits (or newly
opened PRs) will produce no pipeline and block merging until a matching check
succeeds, just as on GitHub. Other GitHub PR activity types (`closed`,
`labeled`, `edited`, etc.) are refused by name.

Patterns follow GitHub's Filter Pattern Cheat Sheet, on refs and on paths alike,
executed by a linear-time matcher without backtracking:

| Metacharacter | Meaning |
|---------------|---------|
| `*` | Zero or more characters, not including `/`. |
| `**` | Zero or more characters, including `/` (`**/` also matches zero directories). |
| `?` | **Zero or one of the preceding character or `[…]` class** — not "any one character". |
| `+` | One or more of the preceding character or `[…]` class. |
| `[…]` | One non-`/` character from the listed characters or inclusive ranges (`[0-9]`, `[a-z]`, `[A-Z]`). |
| `\` | Escapes the next character as a literal (`\*`, `\+`, `\?`, `\[`, `\!`, `\\`). |

```yaml
on:
  push:
    tags:
      - 'v[0-9]+.[0-9]+.[0-9]+'
jobs:
  release:
    runs-on: ubuntu-latest
    steps:
      - run: make release
```

A pattern may open with `!` to exclude, and the list is read **in order**: a
plain pattern selects, a `!` pattern deselects what an earlier one selected, and
a later plain pattern selects it back.

```yaml
on:
  push:
    paths:
      - '**'             # everything…
      - '!docs/**'       # …except the docs…
      - docs/deploy.md   # …except this one after all
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: make check
```

Malformed filter patterns are refused by name rather than matched quietly as
literals:

- A list of nothing but negations — `branches: ['!main']`. Nothing is ever
  selected for `!` to subtract from, so the workflow would run on no branch at
  all. Add one pattern without `!`, or say it with `branches-ignore`.
- `!` inside `branches-ignore`, `tags-ignore` or `paths-ignore`. Those keys are
  an exclusion already.
- A pattern ending in a lone `\`, which has nothing left to escape.
- An unclosed `[`, empty `[]`, reversed range (`[9-0]`), `/` inside `[…]`,
  character-class negation (`[^…]` / `[!…]`), or `+`/`?` with no preceding
  character or `[…]` class to quantify (such as `+foo`, `?foo`, `a++`, `c++/**`).

<!-- example: refused -->
```yaml
on:
  push:
    tags:
      - 'v1.[9-0]'
jobs:
  release:
    runs-on: ubuntu-latest
    steps:
      - run: make release
```

To match a literal `+`, `?` or `[`, escape it with `\`: `c\+\+/**` is everything
under a directory really named `c++`, and `docs/faq\?.md` is the file with a
question mark in its name.

A pattern is at most 256 bytes long, and a longer one is refused by name. The
cost of matching grows with the length of the pattern, and a push asks every
pattern once per changed path. For the same reason one `branches`, `tags` or `paths`
list, or its `-ignore` twin, has at most 200 patterns; a longer one is refused with
the number it has.

## `workflow_dispatch` and `workflow_call` inputs

```yaml
on:
  workflow_dispatch:
    inputs:
      environment:
        description: Which environment to target
        type: environment
        required: true
      level:
        type: choice
        options:
          - debug
          - info
        default: info
jobs:
  run:
    runs-on: ubuntu-latest
    steps:
      - run: ./run.sh --level ${{ inputs.level }}
```

| Key | Type | Meaning |
|-----|------|---------|
| `description` | string | Shown to whoever fills the form. |
| `required` | bool | A required input with no value refuses the run. |
| `type` | string | Defaults to `string` on `workflow_dispatch`; **required** on `workflow_call`. See the table below. |
| `default` | string, number or bool | Must have the declared type, and be one of `options` for a `choice`. |
| `options` | list of strings | **Required** for `choice`, and refused for every other type. Must be non-empty and free of duplicates. |

| `type` | `workflow_dispatch` | `workflow_call` |
|--------|---------------------|-----------------|
| `string` | yes | yes |
| `boolean` | yes | yes |
| `number` | yes | yes |
| `choice` | yes | no |
| `environment` | yes | no |

`workflow_dispatch` takes at most 25 inputs. Input names must look like
`[A-Za-z_][A-Za-z0-9_-]*`, and two names that differ only in a `-` versus `_`
are refused as a pair: both become the same `INPUT_*` variable, and one would
quietly win.

An input is text, not a piece of the workflow: `${DEPLOY_KEY}` typed into the
form reaches the job as those characters, and never as the secret of that name.
See [Values are text](#values-are-text).

## Jobs

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | What the job page shows the job under, beside its id — the id still addresses it in `needs:` and everywhere else. May read `matrix.NAME`, `github.*`, `inputs.NAME` and `github.event.inputs.NAME`, resolved for each matrix variant (`Build on ${{ matrix.os }}` → `Build on linux`); any other expression is refused by name, and so is a resolved name past 255 characters. One that resolves empty shows the id. On a job that calls a reusable workflow it must be a literal, and heads each job it brings: `Shared / Deploy`. |
| `runs-on` | string, non-empty list of strings, or `{ labels: … }` with either | Runner labels required to pick the job up. `group` beside `labels` is refused by name: runners have no groups here. |
| `steps` | list | The job's work. See [Steps](#steps). |
| `needs` | string or list of strings | Jobs that must finish first. |
| `if` | string | Condition evaluated before the job is scheduled — for a job with `needs:`, once they have finished. See [`if:`](#if). |
| `env` | map string→string | Variables for this job, overriding the workflow's. |
| `concurrency` | string or block | Jobs of one group run one at a time. See [The group of a job](#the-group-of-a-job). |
| `container` | string or block | See [Containers](#containers). |
| `services` | map key→string or block | Containers the job's steps talk to, in Docker mode. See [Services](#services). |
| `defaults` | block | `run:` defaults for this job. See [Defaults](#defaults). |
| `strategy` | block | `matrix`, `fail-fast` and `max-parallel`. See [Matrix](#matrix). |
| `environment` | string or `{ name, url, deployment }` | A deployment environment **the repository already has**; a protected one holds the job for approval, and only jobs that declare it read its [secrets](ci.md#secrets-and-workload-identity). See [`environment:`](#environment). |
| `timeout-minutes` | integer | Per-job timeout. Converted to seconds, and the result must land in `1`–`86400` — so `1`–`1440` minutes. |
| `continue-on-error` | bool or expression | A failure of this job does not fail the pipeline. One that could not be started, because its `if:` has no answer, its matrix cannot be made or a field needs a value, still does. An expression is rendered for each matrix variant and must come out `true` or `false`; an empty one [fails the job](#a-value-a-run-does-not-have). See [`fail-fast` and `max-parallel`](#fail-fast-and-max-parallel). |
| `outputs` | map string→string | What the job leaves for the jobs that need it, read from its steps after the last one. See [Outputs](#outputs). |
| `permissions` | `read-all`, `write-all` or map scope→level | What this job's `CI_JOB_TOKEN` may do, instead of the workflow's. See [Permissions](#permissions). |
| `uses` / `with` / `secrets` | — | Reusable workflow invocation. See [Reusable workflows](#reusable-workflows). |

`needs:` must name jobs this workflow declares, and the graph must be acyclic.
A typo is refused rather than treated as "no dependency": `needs: [buidl]` under
a job spelled `build` would otherwise put the job in the first stage, running
next to the very job it was written to wait for.

Jobs are placed into stages by their `needs:` depth — a job with no dependencies
runs first, and every other job runs one stage after the deepest job it needs.
A stage only says when a job's turn comes. Whether the job runs then depends on
the jobs it needs, not on its neighbours: a job that fails skips the jobs that
need it, the jobs that need those, and so on down the chain, and every other job
runs, as on GitHub:

```yaml
on: push
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: make lint
  build:
    runs-on: ubuntu-latest
    steps:
      - run: make build
  report:               # skipped when lint fails
    runs-on: ubuntu-latest
    needs: lint
    steps:
      - run: ./report.sh
  test:                 # runs when lint fails
    runs-on: ubuntu-latest
    needs: build
    steps:
      - run: make test
```

The pipeline ends `failed` all the same, once the last of its jobs has finished,
and until then it is `running`: a merge that requires it is refused, and the
merge queue waits. An approval such a job asks for is asked for beside the
failure too, but the merge queue does not wait for it: once nothing else of the
pipeline is at work, the entry fails, the pipeline is canceled and the next
entry is taken. From the failure on, nobody can approve or start a job of that
pipeline. Canceling the pipeline still stops every job. The stages of the
[native format](ci.md) are its author's order, and there a failed stage skips
all the stages after it.

A pipeline created before this rule finishes by the older one, where a failed
stage skipped every later stage of its file. In a pipeline of several workflow
files that is so for the first file only: what is left of the others finishes by
the rule above.

### `if:`

The expression language of GitHub, which the [native format](ci.md#if) uses too:

- values: `true`, `false`, `null`, numbers (`18`, `-1.5`, `1e3`, `0xff`, `0o17`)
  and single-quoted strings, a quote inside one doubled: `'it''s'`;
- operators: `!`, `<`, `<=`, `>`, `>=`, `==`, `!=`, `&&`, `||` and parentheses, in
  that order; `a == b == c` compares the first two and then what came of it;
- an index and a property: `github['sha']` is `github.sha`, and what `fromJSON`
  returns is read by both, `fromJSON(needs.a.outputs.list)[0].name`;
- the filter `*` over what steps and jobs left, a list: `needs.*.result`,
  `needs.*.outputs.NAME`, `steps.*.outcome`, `steps.*.conclusion`,
  `steps.*.outputs.NAME`, and over what `fromJSON` returns;
- `contains`, in a text or in a list, `startsWith`, `endsWith`, `format`, `join`,
  `fromJSON` and `case`; the status functions are described below.

`if: always() && !contains(needs.*.result, 'failure')` and
`if: contains(fromJSON('["push", "schedule"]'), github.event_name)` read as on
GitHub. What is not chosen is not evaluated: `fromJSON` of an empty output does no
harm behind a false `&&`. Where it has a say, it is an error that fails the job
or the step, and so is a condition of `case` that is neither `true` nor `false`.

`toJSON` is refused by name when the workflow is read (it takes a context as a
whole). `hashFiles(...)` and `runner.os` are accepted in step `if:` conditions
and in `actions/cache*` inputs — where the runner evaluates them against the
workspace and host/container OS (requiring runner protocol 12) — and are refused
in job-level `if:` conditions before a runner starts. A filter over any other
context, `matrix[env.NAME]` and an index that is no name (`needs['a b']`) are
also refused. A string in double quotes is read as one in single quotes; GitHub
refuses it, so write single ones.

The texts `format` and `join` make in one expression are at most 1 MiB together,
which is what GitHub gives an expression, and what its names read is at most 16
MiB. `fromJSON` reads at most 4 MiB of JSON in one expression. An index behind a
filter is asked of every element, as on GitHub: `needs.*.result[0]` is an empty
list, for a result is a text.

A step whose `if:` uses any of this needs a `plombir-git-runner` that reads it
([External runners](#external-runners-of-an-older-version)).

Text is compared without regard to case, by the operators and the functions
alike, as on GitHub: `contains(github.ref_name, 'Release')` is true for
`release/1.2`. The `if:` of a step is read by the runner, and a
`plombir-git-runner` from before this rule still tells `Release` from `release`
in `contains`, `startsWith` and `endsWith`: upgrade the runners together with
the server, or a step may answer such a condition differently from its job.

Two values of different types are compared as numbers, as on GitHub: `true` is 1,
`false`, `null` and an empty text are 0, and a text that is no number equals
nothing and is neither less nor more than anything. Two texts are ordered as
text: `'18' < '9'`. An output and a variable are text, so
`steps.a.outputs.changed == true` is never true — write `== 'true'` — and
`inputs.deploy == 'true'` is not either for a `boolean` input. An input of type
`number` compares with a number as one, be it a number or its text.

A `matrix.NAME` has the type the matrix gives it. With `on: [true]` write
`if: matrix.on` or `matrix.on == true`: `matrix.on == 'true'` is false. With
`on: ['true']` it is the other way round, and `if: matrix.on` alone is true for
`'false'`, a text that is not empty. A job, a cache or an artifact that is left out
for the type of a matrix value alone says so in the job's log, and how to write the
condition. A pipeline created before matrix values had types ends as it began.

The names of steps, of jobs, of their outputs and of matrix keys are the same in
any case: `steps.build.outputs.VERSION` reads the `version` a step wrote. So are
the names of the contexts and the keys of `github`, in every field:
`Matrix.os` is `matrix.os`, and `GitHub.Ref_Name` is `github.ref_name`. An index
is read in every field too: `${{ github['ref_name'] }}` in a `run:` is
`${{ github.ref_name }}`.

Contexts are `github.ref`, `github.ref_name`, `github.event_name`, `github.sha`,
`github.repository`, `github.repository_owner`, `github.event.schedule`,
`github.head_ref`, `github.base_ref`, `env.NAME`, `inputs.NAME` and
`github.event.inputs.NAME`.

**`github.head_ref` / `github.base_ref`** are the branches of a `pull_request`
run, by short name: the one the pull request comes from and the one it targets,
so `if: github.base_ref == 'main'` runs a job only for pull requests into
`main`. For every other event — a push, a dispatch, a schedule, a merge group —
both are `''`, as on GitHub.

**Inputs** are the [`workflow_dispatch` / `workflow_call` inputs](#workflow_dispatch-and-workflow_call-inputs)
of the run, in a job's `if:` and a step's alike. `inputs.NAME` keeps the input's
type, as on GitHub: a `boolean` input is `true` or `false`, so `if:
inputs.deploy` is false for an unticked box, and `inputs.deploy == true` reads
as written. A `number` of `workflow_call` is a number, so `if: inputs.count` is
false for `0`, and for one the caller left out. A `number` of `workflow_dispatch`
is a text there and here, the one that was typed, and a text is false only when it
is empty: write `if: inputs.count > 0`. One left blank in the form has the `default`
of the input, and is empty without one. A `string`, a `choice` and an
`environment` are texts too, `'0'` and `'false'` among them.
`github.event.inputs.NAME` is the
`workflow_dispatch` input as the event carries it — always text, so a boolean
is `'true'` / `'false'`, and `if: github.event.inputs.deploy` alone is true for
both: compare it, `github.event.inputs.deploy == 'true'`. In a run that was not
dispatched or called — a `push` of a workflow that also declares
`workflow_dispatch` — every input is `''`. A name the workflow does not declare
is refused by name, here and in any `${{ inputs.NAME }}` of a `run:` or `env:`,
where GitHub would read it as empty and a typo in a deploy gate would quietly
never deploy. Inside a reusable workflow, `inputs.NAME` is that workflow's
`workflow_call` input, while `github.event.inputs.NAME` is still the dispatch of
the workflow that called it.

```yaml
on:
  workflow_dispatch:
    inputs:
      deploy:
        type: boolean
jobs:
  deploy:
    runs-on: ubuntu-latest
    if: inputs.deploy
    steps:
      - run: ./deploy.sh
```

**`env.NAME` in a job's `if:`** is more than GitHub allows there: the variable of
the workflow's, the container's or the job's own `env:`, by its value —
`${{ github.ref_name }}`, an input or a `matrix.*` value in it included. A
variable that takes `secrets.*`, `needs.*` or `steps.*` has no value before the
job starts, and a job whose `if:` reads one is refused, naming both.

**The `if:` of `actions/cache` and `actions/upload-artifact`** reads what a
step's does, and `matrix.NAME` too: `if: matrix.os == 'linux'` caches in that
variant alone, and so does `if: env.PLATFORM == 'linux'` with
`PLATFORM: ${{ matrix.os }}` in the job's `env:`. One that reads `needs.*`,
`steps.*` or, with a step before it, `env.*` is decided where the action stands,
after the steps before it: the cache is restored there, and an action whose `if:`
is false is named in the job's log. The same goes for one whose `with:` reads
`env.*` (see [Built-in actions](#built-in-actions)); one whose name, key or path
comes out unusable there, or whose `if:` cannot be read, fails the job;
`plombir-git-runner` 0.5.0 and older notes it in the log and goes on. Any other
is decided before the job starts, and its cache is restored before the first
step. Only `secrets.*` is refused. Each enabled cache in a multi-cache job runs at its own step. `plombir-git-runner` decides these conditions from runner protocol 10; for
an older one see [External runners](#external-runners-of-an-older-version).

A **job**'s `if:` is evaluated once and may also read `matrix.NAME`. A job
without `needs:` is decided when the pipeline is built: nothing ran before it,
so `success()`, `always()` and `!cancelled()` are true, `failure()` and
`cancelled()` false, and `needs.*` is refused. A job with `needs:` is decided
when its stage is reached, after the jobs it needs have finished, so its `if:`
may also read what they left — `needs.<job>.outputs.<name>` and
`needs.<job>.result` ([Outputs](#outputs)) — which is the paths-filter pattern:

```yaml
name: CI
on: push
jobs:
  changes:
    runs-on: ubuntu-latest
    outputs:
      backend: ${{ steps.filter.outputs.backend }}
    steps:
      - id: filter
        run: |
          if git diff --name-only HEAD~1 | grep -q '^server/'; then
            echo backend=true >> "$GITHUB_OUTPUT"
          fi
  backend:
    runs-on: ubuntu-latest
    needs: changes
    if: needs.changes.outputs.backend == 'true'
    steps:
      - run: make -C server test
```

A job whose `if:` is false is `skipped`, with the condition in its log, and so
is every job down the chain that needs it — as on GitHub, unless its condition
names a status function. A job in between that ran because its own condition is
`always()` does not end the chain: the job after it needs an `if:` of its own. Neither fails the pipeline. A job that needs others is never
handed to a runner before it is decided, and its `environment` is attached only
once it is to run, so a skipped deploy never asks anyone for an approval.

When every job of a pipeline was skipped, the pipeline is `skipped`, where GitHub
reports a skipped job as a success. A branch rule that asks for a green pipeline and
names no checks does not accept it, nor does the merge queue; [what follows from
it](ci.md#when-every-job-is-skipped).
A pipeline is of all the workflow files the event starts, so one job that ran in any of
them is enough.

The `if:` of a job that calls a [reusable workflow](#reusable-workflows) decides
every job the call brings, before their own conditions are read.

**Status functions** in the `if:` of a job with `needs:` answer for the jobs it
needs and every job those need in turn, as on GitHub — the notify-and-clean-up
pattern:

```yaml
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: make test
  notify:
    runs-on: ubuntu-latest
    needs: test
    if: failure()
    steps:
      - run: ./notify-failure.sh
  cleanup:
    runs-on: ubuntu-latest
    needs: test
    if: always()
    steps:
      - run: ./tear-down-stand.sh
```

- `success()` — every one of them succeeded; a condition that names no status
  function means `success() && <condition>`.
- `failure()` — one of them failed, even one reached only through a job that was
  skipped because of it: `notify: needs: test` runs when `build`, which `test`
  needs, failed.
- `always()` — whatever they did; `!cancelled()` reads the same.
- `cancelled()` on its own is **refused** in a job with `needs:`: a canceled
  pipeline runs nothing more, so a job waiting for it would never run. For the
  same reason `always()` and `!cancelled()` run after a failure, and not after a
  cancellation.

Every job with `needs:` is decided once the stages before its own have finished,
whatever failed in them, and its row carries `when_condition: always`. The
pipeline stays `failed` however green the clean-up is. It may read its matrix from a needed job's outputs
([A matrix from a needed job's outputs](#a-matrix-from-a-needed-jobs-outputs)).

A **step**'s `if:` is read by the runner between steps — see [Steps](#steps) —
so it has all four status functions, and reads `matrix.*`, `steps.*` and
`needs.*` ([Outputs](#outputs)). `steps.*` is not available in a
job's `if:`, which is read before the job's first step runs.

### `environment:`

A name, or a mapping of these keys. Any other key is refused by name.

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | An environment the repository already has. Required. |
| `url` | string | Where the job deployed to: a link on the job and on the environment. |
| `deployment` | bool or expression | `true` by default. With `false` the job uses the environment and is no deployment to it. |

```yaml
on: push
jobs:
  deploy:
    runs-on: ubuntu-latest
    environment:
      name: production
      url: ${{ steps.ship.outputs.page }}
    steps:
      - id: ship
        run: ./deploy.sh && echo "page=https://www.example.org/$CI_SHA" >> "$GITHUB_OUTPUT"
  check:
    needs: deploy
    runs-on: ubuntu-latest
    environment:
      name: production
      deployment: false
    steps:
      - run: ./check.sh
```

**`url`** is read once the last step has ended, of a job that failed as well. It
reads `steps.*`, `needs.*`, `env.*`, `vars.*`, `inputs.*`, `matrix.*` and the `github.*` of
[Expressions](#expressions), one name in each `${{ … }}`. `secrets.*` is refused
there, as on GitHub.

- The job's page links to it as soon as the job has ended. The list of environments
  shows the address of the job that succeeded in the environment last, and the API
  gives them as `environment_url` of a job and `url` of an environment.
- Only an absolute `http://` or `https://` address is kept, of at most 2048 bytes,
  without a user name, a password or a control character in it. One that holds the value
  of a secret is not kept either. The job does not fail for such an address: its log says
  why there is no link. An empty one is none. It does not count towards the megabyte
  that the job's `outputs:` may take.
- A job that is run again starts without an address.
- A `plombir-git-runner` older than the server gives the address of a job that
  succeeded. It gives none when the job failed, and `env.*` in it is the
  workflow's own `env:`, whatever a step wrote to `$GITHUB_ENV`. The job's log says so.

**`deployment`** takes `true`, `false` or one expression over `github.*`, `inputs.*`,
`vars.*`, `matrix.*`, `strategy.*` and the `needs.*` of the jobs this one needs. An
expression that comes out anything but `true` or `false` fails the job. GitHub keeps
a record of every deployment, and `false` is how a job asks for none. Plombir Git
keeps no such record: what a deployment leaves here is its address, so with `false`
the `url` is not read and neither the job nor the environment gets a link. All else is
as without the key: the job waits for the approval of a protected environment and
reads the environment's secrets.

## Steps

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | Label for the step. Without one, the step is called `Run` and the first line of its `run:`, as on GitHub. `matrix.NAME`, `github.*`, `inputs.NAME` and `env.NAME` in it are resolved for each matrix variant; any other expression (`runner.os`) stays as written, since nothing runs a label. |
| `id` | string | The step's id: a letter or `_`, then letters, digits, `-` and `_`. Unique in the job. Later steps read what it left as `steps.<id>.*` — see [Outputs](#outputs). |
| `run` | string | The script. |
| `shell` | string | `bash`, `sh`, `python`, `pwsh`, or a command line of your own with `{0}` where the script goes. Requires `run:`. |
| `uses` | string | A composite action, or one of three built-in actions. See [Actions](#actions). |
| `with` | map | Inputs for that action. |
| `env` | map string→string | Variables for this step. |
| `if` | string | Condition, read between steps. See below. |
| `working-directory` | string | Directory for this step's `run:`, relative to the workspace. Requires `run:`. Expressions in it (`${{ matrix.dir }}`, `${{ inputs.dir }}`) are read before the step starts, and what they became must stay inside the workspace: a `..`, or an absolute path that is not one inside the workspace (`$GITHUB_WORKSPACE/dist`), fails the step by name. |
| `continue-on-error` | boolean | A failure of this step does not fail the job. Works on `run:` and on composite or JavaScript `uses:`. |
| `timeout-minutes` | whole number, 1–1440 | The step is stopped, with everything it started, when it runs longer. Requires `run:`. |

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    defaults:
      run:
        shell: bash
    steps:
      - name: Install tools
        id: tools
        run: |
          mkdir -p "$RUNNER_TEMP/bin"
          echo "$RUNNER_TEMP/bin" >> "$GITHUB_PATH"
          echo "PROFILE=ci" >> "$GITHUB_ENV"
      - name: Flaky integration tests
        timeout-minutes: 20
        continue-on-error: true
        run: make integration
      - name: Unit tests
        shell: sh
        run: make test PROFILE="$PROFILE"
      - name: Report
        if: always()
        shell: python3 {0}
        run: print("done")
```

**Each step is its own process.** The runner executes a job's steps one by one —
on the host, or with `docker exec` in the one container the whole job runs in,
so what one step installs the next one finds — each with its shell, its working
directory, its `env:` and its deadline. Nothing else crosses from one step to
the next: a variable a step `export`s, a directory it `cd`s into and a shell
option it sets all end with it. What does cross goes through the files GitHub
defines:

- `$GITHUB_ENV` — `NAME=value` lines, or `NAME<<DELIMITER` … `DELIMITER` for a
  value over several lines, become variables of every later step. A step's own
  `env:` still wins over them. A line naming a variable the runner sets
  (`CI_*`, `PATH`, `HOME`, …) fails the step — extend `PATH` through
  `$GITHUB_PATH`.
- `$GITHUB_PATH` — each line is a directory put in front of `PATH` for every
  later step.
- `$GITHUB_OUTPUT` — `name=value` lines, or the same `name<<DELIMITER` form,
  become the step's outputs. See [Outputs](#outputs).
- `$GITHUB_STEP_SUMMARY` — Markdown appended to the step's own log.

They count however the step ended, as on GitHub: what a step wrote before it
failed or ran out of its `timeout-minutes` is there for the steps after it and
for the job's `outputs:`, and its summary is in its log. A line that cannot be
read leaves out the file it is in, is named in the log, and fails the step; the
other files still count. This takes a `plombir-git-runner` of the server's
version: an older one leaves out the files of a step that failed.

`GITHUB_WORKSPACE`, `RUNNER_TEMP` and `GITHUB_ACTIONS=true` are set as on
GitHub. Each file is capped at 1 MiB and is read as the regular file the runner
made: a step that leaves a link, a pipe or a directory in its place fails, and so
does the next one when something already has the name of one of its own files in
`$RUNNER_TEMP` (`step-N.<ext>`, `env-N`, `path-N`, `summary-N`, `output-N`,
`state-N`, with the step's number). `$RUNNER_TEMP` is empty when the job starts
and is deleted when it ends.

**The shells start the way GitHub starts them.** `bash` is
`bash --noprofile --norc -eo pipefail {0}`, `sh` is `sh -e {0}`, `python` is
`python {0}`, `pwsh` is `pwsh -command ". '{0}'"`. A step without `shell:` takes
the job's `defaults.run.shell`, then the workflow's, and with none of them is
GitHub's unspecified shell: `bash -e {0}`, or `sh -e {0}` where there is no
bash. `cmd` and `powershell` are refused — the runners are Linux.

**Conditions are read between steps.** `success()` is "no earlier step failed",
`failure()` its opposite, `always()` runs regardless and `cancelled()` is false
(a canceled job stops where it stands). A condition that names none of them
means `success() && <condition>`. A step whose condition says no is shown as
skipped. `matrix.NAME` is the value of the job's own variant, with the
[type](#if) the matrix gives it: `if: matrix.os == 'linux'` leaves the step
out of the other variants. Only the `if:` of `actions/checkout`, which is done
for every job, may not read it. A status function other than `success()` on
`actions/cache` is refused: a cache is saved once, after a job that succeeded,
not in the sequence. `actions/upload-artifact` and `actions/download-artifact`
support `always()`, `failure()` and `!cancelled()` and run at their position
between steps.

**A failure stops the job.** After a step fails, the steps after it are
skipped, unless their condition asks for `failure()` or `always()`. A failing
step with `continue-on-error: true` is recorded as failed and counts as a
success for the job and for the steps after it — GitHub's *outcome* and
*conclusion*.

The job page lists the steps of a job with their status, and each step keeps
its own log; the job's log carries every step under a header naming it.
When a job is canceled or its runner is lost, the step it was stopped in is
shown as cancelled and the steps after it as skipped.

**External runners have to speak the step protocol.** A `plombir-git-runner`
built before the step model would run a job's steps as one script and drop
every step policy, so the server never hands it a job of steps: its poll is
answered `426` naming the job, and the job waits for an upgraded runner.
Native `.plombir-git-ci.yml` jobs run on either.

A runner too old for one job is handed the next one it can run, in the order of
the queue; `426` is its answer only when there is none anywhere behind the first.
An agent run's job is passed over in the same way by a runner that cannot start
its egress proxy.

#### External runners of an older version

Update `plombir-git-runner` together with the server. A runner below protocol 8
is not handed a job that puts an output into `env:` or `working-directory`: it
would read a `${NAME}` in the output as a variable of the job. One below protocol
10 is not handed a job with a step whose `if:` it cannot read — a number, `null`,
`<`, a filter such as `needs.*.result`, an index, `format`, `join`, `fromJSON` or
`case` — or that spells the `id` of a step or of a needed job in another case than
it is declared in. One below protocol 11 is not handed a job that uses
`actions/download-artifact`, multiple `actions/upload-artifact` steps, an
`actions/upload-artifact` followed by later steps, any `actions/upload-artifact`
in a workflow that also uses `actions/download-artifact`,
`if-no-files-found: error|ignore`, `retention-days` (other than `0`),
`overwrite: true`, an explicit `include-hidden-files` (`false` or `true`),
`if: always()` / `failure()` on an upload, a runtime-evaluated or non-legacy
artifact name, or reads `steps.<id>.outputs.artifact-id` (including in
`environment.url`); a job whose only `actions/upload-artifact` is a simple
trailing step with `include-hidden-files` omitted in a workflow with no
downloads still runs on older runners (which pack workspace-relative paths
without a global PAX root header and still include hidden files — noted in the
job log).
Upgrade the server first, then upgrade the runners immediately. A newer runner
requires the server's versioned cache restore endpoint. Running a new runner
against an older server is unsupported.

A runner below protocol 12 is not handed a job that uses `actions/cache/restore`,
`actions/cache/save`, multiple `actions/cache` steps, `restore-keys`,
`fail-on-cache-miss: true`, `lookup-only: true`, `hashFiles(...)`, `runner.os`
in step or action conditions, cache or artifact inputs, workflow, job or step
`env`, services, job outputs, step names, `run` or `working-directory`,
uses a non-ASCII Actions cache key, or reads `cache-matched-key` /
`cache-primary-key`; a job with a single simple `actions/cache` (`path` + `key`)
still runs on older runners.
The log of a job that waits for a newer runner says so. Every
other job of steps goes to runners of protocols 7, 8 and 9 as it did before the
server was upgraded, and runs there as it did. That is not always what the workflow
says, and the job's log then names what was different:

- `actions/cache` and `actions/upload-artifact` whose `if:` waits for `needs.*`,
  `steps.*` or a variable the workflow does not declare are not run;
- one whose `if:` or `with:` reads `env.*` takes the workflow's own `env:`,
  whatever a step wrote to `$GITHUB_ENV`, and so do the job's `outputs:`;
- `${{ env.NAME }}` in a `run:`, an `env:` and a `working-directory` is the
  workflow's own `env:` too;
- `steps.<id>.*` of either action is empty, `cache-hit` included;
- the `outputs:` of a job that failed are empty, and it has no `environment.url`; that
  of another job reads `env.*` as its `outputs:` do;
- the `if:` of a step may be answered otherwise: `contains`, `startsWith` and
  `endsWith` tell upper case from lower case there, `==` and `!=` take `true` and
  `'true'` for equal, and tell a letter beyond a–z from its capital;
- on runners below protocol 11, a trailing `actions/upload-artifact` with
  `include-hidden-files` omitted still packs hidden files (set
  `include-hidden-files: false` explicitly to require protocol 11).

The last is named for every `if:` whose answer could differ, whether it did or
not: `startsWith(github.ref, 'refs/tags/v')` is, `env.DEPLOY == 'true'` and
`contains(github.ref_name, '.')` are not. One thing the log does not name: such a
runner reads `steps.<id>.outputs.VERSION` as empty when the step wrote `version`.

## Outputs

A step with an `id:` leaves values for the steps after it, and a job leaves
values for the jobs that need it — the same contexts GitHub has:

```yaml
name: Release
on: push
jobs:
  version:
    runs-on: ubuntu-latest
    outputs:
      number: ${{ steps.read.outputs.number }}
    steps:
      - id: read
        run: echo "number=$(cat VERSION)" >> "$GITHUB_OUTPUT"
      - if: steps.read.outputs.number != ''
        run: echo "building ${{ steps.read.outputs.number }}"
  publish:
    runs-on: ubuntu-latest
    needs: version
    env:
      VERSION: ${{ needs.version.outputs.number }}
    steps:
      - if: needs.version.result == 'success'
        run: ./publish.sh "$VERSION"
```

| Expression | Value |
|------------|-------|
| `steps.<id>.outputs.<name>` | What the step wrote to `$GITHUB_OUTPUT`. |
| `steps.<id>.outcome` | `success`, `failure` or `skipped` — before `continue-on-error`. |
| `steps.<id>.conclusion` | The same after `continue-on-error`: a failure it let through is `success`. |
| `needs.<job>.outputs.<name>` | What the needed job's `outputs:` resolved to. |
| `needs.<job>.result` | `success`, `failure`, `cancelled` or `skipped`. |

They are read in a step's `run:`, `env:`, `working-directory` and `if:`.
`needs.*` is also read in the job's `if:` (see [`if:`](#if)) and its `env:`,
which is set when the job starts;
`steps.*` is not — a job variable exists before the first step runs. A job's
`outputs:` reads `steps.*`, `needs.*` and `env.*`, and is resolved after its
last step: `env.NAME` there is what the variable holds by then, one a step wrote
to `$GITHUB_ENV` included. A `plombir-git-runner` below protocol 10 reads only
what the workflow's `env:` maps say
([External runners](#external-runners-of-an-older-version)).

**A name that resolves to nothing is refused when the workflow is read, not
read as the empty string.** `steps.<id>` has to be a step of the same job that
runs *before* the one reading it (a job's `outputs:` may name any of its
steps); `needs.<job>` has to be a job this one lists under `needs:`. A typo
fails the file with the site and the name. An output a step simply did not
write is the empty string, as on GitHub.

**Limits.** A job's outputs, all steps together, are capped at 1 MiB, as on
GitHub. The step whose `$GITHUB_OUTPUT` passes it fails, naming the output — it
is never cut. The jobs of one run may leave 50 MiB together, as on GitHub; the
job that passes it fails, and its outputs are not kept.
What the expressions of one step read is counted at every use: at most 16 MiB go
into its script and its fields, and at most 16 MiB into the variables it is
given. Past that the step fails and its log names the expression. A long value
is better read once, into a variable of the step's `env:`, or left in a file. A
runner older than protocol 10 does not count: a job that would pass the limit by
the outputs of the jobs it needs is not handed to it and fails.
A job's `outputs:` are masked like its log before another job can
read them, so a secret a step echoed into one arrives as `***`.

**`::set-output` is refused.** GitHub disabled the workflow command; a `run:`
that contains it fails the file, and a step that prints one at run time fails
naming it, rather than leaving an output that was never set.

A job that failed leaves its `outputs` as well, with what its steps had written
until then, as on GitHub: a job with `if: failure()` or `always()` reads them.

A matrix job's `outputs` are those of the variant that finished last with
success — of the last that left any when none succeeded — and its `result` is
`failure` if any variant failed.
`needs.*` is not available in a job's `runs-on`, `container.image` or
`environment`: those are decided when the pipeline is built, before any job ran.

### Keys parsed only so they can be refused

These are in the schema for one reason: to fail with their own name instead of
serde's "unknown field", and never to be silently dropped.

<!-- example: refused -->
```yaml
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
      options: --privileged
    steps:
      - name: Build
        continue-on-error: ${{ matrix.experimental }}
        run: cargo build
```

| Key | Why it is refused |
|-----|-------------------|
| step `continue-on-error` from an expression | It needs a value the workflow does not have when it is read. Write `true` or `false`. A *job's* `continue-on-error` may be an expression: it is rendered per matrix variant. |
| step `shell`, `timeout-minutes`, `working-directory` without `run` (and `continue-on-error` on built-in `uses:`) | They would apply to nothing. |
| `container.options` | Raw `docker run` flags would let a committed workflow undo the sandbox the runner builds around the job — the dropped capabilities, `no-new-privileges`, the pid/memory/cpu limits. There is no honest partial support. A job that needs more memory or CPUs gets them from the operator: `[ci]` `job_memory` / `job_cpus` / `job_pids` for the built-in runner, `--job-memory` / `--job-cpus` / `--job-pids` on an external runner the job selects with `runs-on:`. |

## Actions

A `uses:` step runs a **composite action**, or one of the built-in actions this
engine implements itself.

### Built-in actions

| `uses:` | What happens |
|---------|--------------|
| `actions/checkout@…` | Nothing — the workspace already holds the pipeline's commit, so the step is skipped. Only a host job on the embedded runner can run `git` against it; in a container, and on an external runner, the workspace is files without a usable `.git` (see [What the job sees](ci.md#what-the-job-sees)). |
| `actions/cache@…` | Restores and saves an Actions cache; supports `restore-keys`, `runner.os`, `hashFiles()`, `fail-on-cache-miss`, `lookup-only`, and multiple caches per job (from runner protocol 12). |
| `actions/cache/restore@…` | Restores (or looks up with `lookup-only: true`) a cache without scheduling a post-job save (requires runner protocol 12). |
| `actions/cache/save@…` | Saves a cache immediately at that step, including under `if: always()` / `failure()` (requires runner protocol 12). |
| `actions/upload-artifact@…` | Publishes files as a pipeline artifact (native [artifacts](ci.md#artifacts) store; multiple per job and in-step execution from runner protocol 11). |
| `actions/download-artifact@…` | Downloads and unpacks artifacts published by jobs of the **same pipeline** into the workspace (requires runner protocol 11). |

These built-in actions are never loaded from a repository, whatever the version
after the `@`.

The `key`, `name` and `path` of a cache and of an artifact read `env.NAME` as it
is where the action stands, with what the steps before it wrote to
`$GITHUB_ENV`:

```yaml
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo "WEEK=$(date +%V)" >> "$GITHUB_ENV"
      - uses: actions/cache@v4
        with:
          path: node_modules
          key: modules-${{ env.WEEK }}
      - run: npm ci
```

With an `id:`, each leaves `steps.<id>.outcome` and `steps.<id>.conclusion` —
`success`, `failure`, or `skipped` when its `if:` was false or a step before it
had failed. `actions/cache` and `actions/cache/restore` also leave:
- `cache-hit`: `'true'` on an exact match of `key`, `'false'` on a `restore-keys`
  prefix match, and empty on a miss;
- `cache-matched-key`: the key of the restored entry (exact or prefix match);
- `cache-primary-key`: the resolved primary `key` (for handing to a later
  `actions/cache/save` step).

```yaml
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - id: modules
        uses: actions/cache@v4
        with:
          path: node_modules
          key: ${{ runner.os }}-node-${{ hashFiles('**/package-lock.json') }}
          restore-keys: |
            ${{ runner.os }}-node-
      - if: steps.modules.outputs.cache-hit != 'true'
        run: npm ci
      - run: npm test
```

A job may declare up to 16 cache actions (`actions/cache`,
`actions/cache/restore`, `actions/cache/save`); each has its own key, paths, and
outputs, and `actions/cache` steps that did not hit an exact match save in
reverse declaration order once the job succeeds. A `plombir-git-runner` below
protocol 10 leaves `cache-hit` empty always, and such a step runs every time;
the job's log says so
([External runners](#external-runners-of-an-older-version)).

### Composite actions

An `action.yml` at the root of `acme/greet`, tagged `v1`:

<!-- example: action acme/greet@v1 -->
```yaml
name: Greet
inputs:
  who:
    required: true
  greeting:
    default: Hello
outputs:
  said:
    value: ${{ steps.say.outputs.text }}
runs:
  using: composite
  steps:
    - id: say
      shell: bash
      run: echo "text=${{ inputs.greeting }}, ${{ inputs.who }}" >> "$GITHUB_OUTPUT"
```

and a workflow that uses it (`acme/tools/greet@<sha>` would name a directory
of a repository, `./.gitea/actions/greet` one of the workflow's own):

```yaml
on: push
jobs:
  build:
    steps:
      - id: hi
        uses: acme/greet@v1
        with:
          who: world
      - run: echo "${{ steps.hi.outputs.said }}"
```

The action is loaded when the workflow is read, on the server, and its steps
are written into the job in place of the `uses:` step; both runners then run
plain steps. Where it comes from:

| `uses:` | Read from |
|---------|-----------|
| `./path` | The workflow's own repository, at the commit being built. Always allowed. |
| `owner/repo[/path]@ref` | First a repository of this instance: a **public** one, or the workflow's own — a private repository of somebody else is refused. When the instance has no such repository, the upstream forge (`https://github.com` unless the operator set another). |

The operator decides which of those may be used, in `[ci]`:

| Key | Default | Meaning |
|-----|---------|---------|
| `actions_sources` | `["instance"]` | `"instance"`, `"upstream"`, both, or `[]` for neither. A `uses:` from a source that is not listed fails the workflow, naming the source. |
| `actions_upstream_url` | `"https://github.com"` | The forge `"upstream"` means: `https://`, or a `file://` directory of mirrors. |
| `actions_require_full_sha` | `false` | Load `owner/repo@ref` only by a full 40-character commit SHA, never a tag or a branch that can move. |
| `actions_cache_max_mb` | `1024` | Upstream actions are fetched (one commit deep) into a cache under the repository root and kept by commit; one fetch may not write more than this, and the actions used least recently are evicted past it. `0` removes the ceiling. |

A tag or a branch is resolved to a commit every time the workflow is read; the
job log's first step for the action says which commit, and from where.

**An action's steps run with your job's variables, not with your secrets.**
A job is given only the secrets the workflow names somewhere in it, and each
step's process gets only those it names itself — in its `run:`, `env:`,
`with:`, `working-directory` or `if:` — plus those the workflow's and the
job's `env:` name, which every step gets as on GitHub. An action's steps get
exactly what the workflow's step hands the action in `with:` or `env:`,
whatever the action's own text says; one handed nothing sees no secret. Every
secret value is still masked in every log. What an action does with an input
you hand it is up to the action, so allow `"upstream"` only for forges whose
actions you would paste into a workflow yourself, and pin them
(`actions_require_full_sha`).

`plombir-git-runner` scopes secrets this way from runner protocol 4; an older
runner is not handed a job that names a secret (`426`, naming the job), and
the job waits for one that is. A job translated before this change keeps the
old reading — every secret to every step — until its pipeline is run again. A
native `.plombir-git-ci.yml` job is not affected: it gets all of the
repository's secrets, as GitLab CI variables do.

What `action.yml` (or `action.yaml`) may say:

- `name`, `description`, `author`, `branding` — read by people, not by the engine. Extra top-level metadata keys (such as `env:` in `softprops/action-gh-release`) are ignored, as on GitHub;
- `inputs.<name>`: `description`, `required`, `default`, `deprecationMessage`. A
  `with:` key the action does not declare, and a required input the step does
  not give, fail the workflow;
- `outputs.<name>`: `description`, `value` (unknown keys inside an output
  entry are refused, matching GitHub's `action.yml` schema). The caller reads
  them as `steps.<id>.outputs.<name>`;
- `runs.using: composite` and `runs.steps`. Each step takes `name`, `id`,
  `run` with its `shell` (required, as on GitHub), `uses` — another composite
  action, at most 10 deep —, `with`, `env`, `if`, `working-directory` and
  `continue-on-error`. Scalar numbers and booleans in `env:` and `with:` become
  strings, as on GitHub.

`continue-on-error: true` on the calling step of a composite or JavaScript
action lets the job continue when the action fails. Inside a composite action
called under `continue-on-error: true`, status functions (`success()`,
`failure()`, `always()`, `!cancelled()`) read the status of the composite
action itself (not the outer job), as in GitHub's runner: after a failing inner
step, later steps without a status function or with `success()` are skipped,
while steps with `failure()`, `always()`, or `!cancelled()` still run, and the
same rule holds for nested composite actions. Outputs declared by the action
are still evaluated after its steps finish — even when an inner step failed —
and `steps.<id>.outcome` is `failure` while `steps.<id>.conclusion` is
`success`. Without `continue-on-error: true` in the call chain, composite
actions keep their original expansion (the calling step's `if:` is combined
directly with each inner step's `if:`; if the calling `if:` reads an `env.*`
variable that an earlier inner step mutates via `$GITHUB_ENV`, later steps
re-evaluate that `env.*`). For a JavaScript action with `pre` under
`continue-on-error: true`, a failing `pre` skips `main`, still runs `post` (to
clean up after `pre`, matching GitHub), and records `steps.<id>.outcome` as
`failure` and `conclusion` as `success`. (Two differences from GitHub's runner
stem from running `pre` inline rather than in a separate pre-job phase: under
`continue-on-error: true` a failing `pre` stops `main` here whereas GitHub lets
`main` run, and when an action without `pre` precedes one with `pre` their
`post` steps run in reverse order of entry rather than running the `pre`-bearing
action's `post` last.)

Step IDs `__step<N>`, `__action<N>` and `__action<N>__…` (positive decimal
`<N>`) are reserved for generated steps and omitted from `steps.*` filters.

Built-in actions (`actions/checkout`, `actions/cache`, `actions/cache/restore`,
`actions/cache/save`, `actions/upload-artifact` and `actions/download-artifact`)
inside a composite action keep their normal semantics whenever neither the
calling step nor the inner step asks to run after a job failure — including
when the calling step sets `continue-on-error: true` (a failing earlier step
inside the composite action skips later built-in cache/artifact steps, and a
runtime failure of any of these cache or artifact actions stops later
normal steps of the action and marks the action's `outcome` as `failure`
without failing the outer job).

After a job failure, `actions/cache/restore`, `actions/cache/save` and the
two artifact actions can still run when their conditions allow it. If the
calling or inner `if:` asks `actions/checkout` or combined `actions/cache`
to run after a job failure, the workflow is refused by name.

A job with a built-in action that inherits `continue-on-error: true` requires
runner protocol 13. Older runners pass over that job and receive HTTP 426
if there is no compatible job to take. Shell-only composites and built-in
actions without this flag retain their previous protocol requirements.

Inside the action, `${{ inputs.<name> }}` is the value the step gave, and
`github.action_repository` / `github.action_ref` name the action. The steps run
in the caller's job, so every other expression means what it means there.

**An action that runs files of its own.** `${{ github.action_path }}` is the
action's directory, read whole in a step's `run:`, `env:` values and
`working-directory`; `$GITHUB_ACTION_PATH` is the same directory in the step's
environment:

<!-- example: action acme/lint@v1 -->
```yaml
name: Lint
runs:
  using: composite
  steps:
    - shell: bash
      run: ${{ github.action_path }}/lint.sh
    - shell: bash
      working-directory: ${{ github.action_path }}/rules
      run: ./check-all.sh "$GITHUB_WORKSPACE"
```

When any step of an action names its directory, the server keeps an archive of
the action's directory at the resolved commit — as it does for a
[JavaScript action](#javascript-actions) — and the runner unpacks it before
the step and sets `GITHUB_ACTION_PATH` on every `run:` step of the action. For
`./path` the directory is that path of the workspace. An action that never
names its directory gets no archive and runs as before. A `working-directory`
under the action's directory stays inside it: `${{ github.action_path }}/..`
fails the step.

`plombir-git-runner` fetches a composite action's files from runner protocol
6; an older runner is not handed such a job (`426`, naming the job), and the
job waits for one that is.

The calling step's `id` belongs to the final step that evaluates the action's
`outputs`. An observer with `if: always()` sees the following when an inner
step fails and the call has no explicit `if:`.

| Calling step | `steps.<id>.outcome` | `steps.<id>.conclusion` | Outputs |
|---|---|---|---|
| Default | `skipped` | `skipped` | Empty. The failure skips the final step under the implicit `success()`. |
| `continue-on-error: true` | `failure` | `success` | The final step evaluates the declared outputs, including values written before the failure. |

The default row assumes no enclosing call absorbs the failure. In that case
each inner step and the final step evaluate their own conditions. An explicit
`always()` can still run after a failure, even if an earlier setup step was
skipped.

Refused, by name:

| What | Why |
|------|-----|
| `runs.using: node10` or any Node runtime but `node12`, `node16`, `node20`, `node24` | Not a runtime this engine knows. |
| `runs.using: docker` | A Docker action is a container the workflow builds; refused like `container.options`. |
| `github.action_path` anywhere but whole in a step's `run:`, `env:` or `working-directory` — an `if:`, the `with:` of an action the action calls, part of a larger expression | Each of those would need the directory of a different action, or before the files are there. |
| `secrets.*` inside the action | An action has no secrets context, as on GitHub; the workflow passes what it needs as an input. |
| `timeout-minutes`, `shell`, `working-directory`, `run` on the calling step | They have no single step to apply to. |
| `timeout-minutes` on an action's step | GitHub does not allow it either. |
| Any other key inside `outputs.<name>` or `runs:` of `action.yml` | Unknown output or execution settings cannot be honoured safely and are refused rather than silently dropped. |

### JavaScript actions

`runs.using: node12`, `node16`, `node20` or `node24` — `actions/setup-node`,
`actions/setup-go`, `actions/setup-python` and most of the Marketplace. Loaded
from the same sources, under the same `[ci] actions_*` policy, as a composite
action:

<!-- example: action acme/hello@v1 -->
```yaml
name: Hello
inputs:
  who:
    required: true
outputs:
  greeting:
    description: what was said
runs:
  using: node20
  pre: dist/pre.js
  main: dist/index.js
  post: dist/post.js
  post-if: success()
```

```yaml
on: push
jobs:
  build:
    steps:
      - id: hello
        uses: acme/hello@v1
        with:
          who: world
      - run: echo "${{ steps.hello.outputs.greeting }}"
```

When the workflow is read, the server packs the action's directory at the
resolved commit into an archive it keeps (`_ci_action_archives` under the
repository root, within `actions_cache_max_mb`, least recently used evicted).
The job gets three kinds of step: `pre` (when the action has one, under its
`pre-if`, `always()` by default) and `main` where the `uses:` was, and `post`
after the job's last step — the last action's first — when `main` ran and its
`post-if` (`always()` by default) holds. Each runs `node <action>/<file>` in
the workspace, with what a GitHub runner gives an action:

| What | Here |
|------|------|
| `INPUT_<NAME>` | Each input: the step's `with:`, else the default. `NAME` is the input's in capitals, with a `_` for a space and everything else as it is: `foo.bar` is `INPUT_FOO.BAR`. A default that reads `github.token` or `github.server_url` gets the empty string for them — `setup-node`'s and `setup-go`'s `token` default is empty here. |
| `$GITHUB_OUTPUT`, `$GITHUB_ENV`, `$GITHUB_PATH`, `$GITHUB_STEP_SUMMARY` | As for any step. The calling step's `id` is the `main` step's, so `steps.<id>.outputs.*` is what it wrote. |
| `$GITHUB_STATE` | What `pre` or `main` writes there, `post` and the later steps of the same use read as `STATE_<name>`, also when the step that wrote it failed. Any name will do that has no `=`. |
| `GITHUB_ACTION_PATH`, `GITHUB_ACTION_REPOSITORY`, `GITHUB_ACTION_REF`, `GITHUB_ACTION` | The action's directory, `owner/repo`, the ref the workflow named, the step's id. |
| `GITHUB_REPOSITORY`, `GITHUB_REPOSITORY_OWNER`, `GITHUB_SHA`, `GITHUB_REF`, `GITHUB_REF_NAME`, `GITHUB_EVENT_NAME`, `GITHUB_RUN_ID`, `GITHUB_WORKSPACE`, `GITHUB_EVENT_PATH`, `RUNNER_OS`, `RUNNER_ARCH`, `RUNNER_TEMP` | Every step gets these, from the run's own `CI_*`. `$GITHUB_EVENT_PATH` is `{}`: no webhook payload is kept for a run. |
| `RUNNER_TOOL_CACHE` | A directory that outlives the job, so a toolchain is downloaded once per branch: the jobs of a branch share one, and so do those of a pull request from a branch of the repository; no other job reads it. A new one begins with a copy of the tools the `setup-*` actions installed for the default branch, 2 GiB of them at most and none that a job changes just then; what a branch does to its copy stays with it. A job for a pull request from a fork, a tag or a merge group gets an empty one that is deleted with the job. One no job used for 14 days is deleted, and on the embedded runner also when its branch is. All that a runner keeps may take 20 GiB together (`[ci]` `tool_cache_max_mb` for the built-in one, [`tool_cache_max_mb` in `runner.toml`](runner.md#tool-caches) for an external one; `0` is no limit): past it those unused for longest go first, and those of default branches last. A separate runner is not told that a branch was deleted: one made again under its name within 14 days finds the old directory. Mounted at `/plombir-git/toolcache` in a job container. |
| `::add-mask::<value>` | Any step may print it, a JavaScript action's or a `run:`; the value is `***` in that step's log and every later one, the command's own line included. `%0A`, `%0D` and `%25` in it stand for a line feed, a carriage return and `%`, as `core.setSecret` writes them, and each line of a value of several lines is masked on its own as well: [what is not](ci.md#the-job-log). Other workflow commands (`::group::`, `::error::`, …) stay in the log as text. |

Node is the one on the runner's `PATH`, or in the image of the job; a
step that finds none fails saying so. `plombir-git-runner` runs JavaScript
actions from runner protocol 5; an older runner is not handed a job with one
(`426`, naming the job). Secrets reach an action's steps as for a composite
action: only what the calling step hands it.

Not emulated — an action that needs one of these fails the way it fails
anywhere it is missing:

| Variable or context | Why |
|---------------------|-----|
| `ACTIONS_RUNTIME_TOKEN`, `ACTIONS_RUNTIME_URL`, `ACTIONS_CACHE_URL`, `ACTIONS_RESULTS_URL` | GitHub's artifact and cache services (`actions/upload-artifact@v4` as an action, `@actions/cache`). Caching inside `setup-*` reports the cache service unavailable and goes on; use the built-in `actions/cache` and `actions/upload-artifact`. |
| `ACTIONS_ID_TOKEN_REQUEST_URL`, `ACTIONS_ID_TOKEN_REQUEST_TOKEN` | GitHub's OIDC endpoint. Here a job with `permissions: id-token: write` exchanges `CI_JOB_TOKEN` at `CI_OIDC_TOKEN_URL` (see [Permissions](#permissions)). |
| `github.token`, `GITHUB_TOKEN` | GitHub's token does not exist here, and the job token is never handed to an action under its name: it would travel to whatever API the action calls. |
| `GITHUB_SERVER_URL`, `GITHUB_API_URL`, `GITHUB_GRAPHQL_URL` | This instance does not speak GitHub's API. An action that defaults to `https://github.com` keeps doing so. |

### Inputs of the built-in actions

An input the four built-in actions do not implement fails the workflow.
`actions/checkout` accepts exactly:

<!-- inventory: checkout-inputs -->
```text
fetch-depth
```

Accepted at any value, including `0`. A host job on the embedded runner
works in a worktree that carries the repository's full history, so "at least
this much history" is met. In a container, and on an external runner, `git`
cannot read the workspace's history at all — the value is still accepted, and a
step that runs `git` there fails; see [What the job sees](ci.md#what-the-job-sees).
Everything else the real action takes — `ref`, `repository`, `path`,
`submodules`, `lfs`, `sparse-checkout`, `clean`, `persist-credentials` —
changes what ends up in the workspace, and the workspace answers to none of
them. A job that asked to check out a different branch would otherwise have run
green against the pipeline's own commit.

`actions/cache` and `actions/cache/restore` accept exactly:

<!-- inventory: cache-inputs -->
```text
path
key
restore-keys
fail-on-cache-miss
lookup-only
```

`actions/cache/save` accepts `path` and `key` only. Unsupported inputs such as
`enableCrossOsArchive`, `save-always` and `upload-chunk-size` are refused by
name.

- `path` takes one path or [pattern](ci.md#paths-and-patterns) per line (`!`,
  `~`, and a leading `${{ github.workspace }}` prefix included). All Actions
  caches fingerprint the normalized `path` list (analogous to GitHub's cache
  `version`), so two cache steps with the same `key` and different `path` sets
  never collide on exact or prefix restores. Positive-only lists are sorted and
  deduplicated. With exclusions, order matters and a space after `!` is literal.
  The root `.git` directory is excluded from saves and restores. The job log
  warns about this. Restoring a cache cannot write through links into `.git`. Cache
  archives can preserve links to tools outside the workspace, but extraction
  cannot write through them. Packing skips FIFOs and logs one warning per
  affected archive. Cache extraction uses the same entry and unpacked-byte
  limits as artifact downloads.
- A simple `actions/cache` and a separate restore or save can share an entry.
  After upgrading, the first lookup of an old unversioned Actions entry can
  miss. Native `.plombir-git-ci.yml` caches retain their own keys and behavior.
  The first successful save wins until expiry or loss of the archive file.
  A later save logs that the key is already present and keeps the original.
- Keys are case-sensitive, including the exact-hit result. GitHub's
  [cache action](https://github.com/actions/cache/blob/main/src/utils/actionUtils.ts)
  ignores case when comparing a returned key with the requested key. This
  comparison does not describe how its server searches for entries.
- `key` is 1–512 UTF-8 bytes without commas or control characters; it may read
  `${{ runner.os }}`, `${{ hashFiles(...) }}`, `env.*`, `steps.*`, `needs.*`,
  `matrix.*`, `inputs.*`, and `github.*`. When `hashFiles(...)` matches no file
  it returns `""` — a key like `Linux-cargo-` remains valid and succeeds, while
  a key that becomes completely empty after substitution fails the step.
- `restore-keys` takes up to 16 newline-separated prefixes searched in declared
  order using byte-order prefix matching; blank lines are skipped. Matching a
  prefix sets `cache-hit: 'false'` and `cache-matched-key` to the matched key.
- `fail-on-cache-miss` (`true`/`false`, default `false`) fails the step when
  neither `key` nor any `restore-keys` prefix matches.
- `lookup-only` (`true`/`false`, default `false`) checks for a matching entry
  and populates `cache-hit` / `cache-matched-key` without downloading,
  unpacking, or scheduling a save.
- **Scope:** every job writes strictly to its own ref (`refs/heads/<branch>`,
  `refs/pull/<n>/head`, `refs/tags/<tag>`, `refs/merge-queue/<id>`) and reads
  `[own, default_branch]`. A fork pull request can read the default branch's
  cache (no wider than the legacy single cache) and can never write into the
  default branch or another branch/PR. Deleting a branch or tag expires its
  scoped entries. The retention sweep removes their files.
- **`hashFiles(...)`:** runs on the runner against the workspace using safe
  `openat(..., O_NOFOLLOW | O_NONBLOCK)` traversal (regular files only; FIFOs,
  sockets, devices, and symlinks outside the workspace are skipped safely;
  hidden files are included; `--follow-symbolic-links` is supported within the
  workspace). Hard limits: 50 000 files, 1 GiB read per call, 64 patterns, 32
  calls per step, and 500 000 visited entries per call. Permission errors and
  unresolvable symlink loops fail the operation. Matching files are hashed in
  deterministic workspace traversal order across runners. With several
  patterns the digest can differ from GitHub's. Timeouts and cancellation
  stop hashing and extraction.
- A cache with nothing in it is not saved, and a job canceled or disconnected
  mid-upload never publishes a partial archive.

`actions/upload-artifact` accepts exactly:

<!-- inventory: upload-artifact-inputs -->
```text
name
path
if-no-files-found
retention-days
overwrite
include-hidden-files
compression-level
```

- `path` is required and takes one path or [pattern](ci.md#paths-and-patterns)
  per line, `!`, `~` and a leading `${{ github.workspace }}` /
  `${{ github.workspace }}/...` prefix included. The stored `tar` archive keeps
  workspace-relative paths for human downloads and records the common upload
  directory in a global PAX `comment` header so `actions/download-artifact`
  unpacks from that common root (avoiding `dist/dist`). Archives saved before
  this upgrade (or by a protocol-10 runner without that PAX header) have no
  recorded root, so `actions/download-artifact` unpacks them preserving their
  full workspace-relative paths.
- `name` defaults to `artifact` and follows GitHub's artifact naming rules: 1–255
  bytes, no leading or trailing whitespace, not `.` or `..`, and none of
  `" : < > | * ? \ /`, CR, LF or control characters (spaces such as `SARIF file`
  are accepted). Both `name` and `path` may read `matrix.NAME`, `github.*`,
  `inputs.NAME`, `github.event.inputs.NAME` and `env.NAME`.
- `if-no-files-found` takes `warn` (default: logs a warning and succeeds),
  `error` (fails the step) or `ignore` (succeeds without a warning).
- `retention-days` takes a whole number from `0` to `90` (`0` means use the
  repository's default retention policy, as on GitHub; `1`–`90` clamps expiry to
  the minimum of `retention-days` and the repository's configured artifact
  retention policy).
- `overwrite` takes `true` or `false` (default `false`). **Difference from
  GitHub:** Plombir Git keeps uploaded artifacts append-only and downloads pick
  the latest non-expired upload. When `overwrite` is `false` and the same name
  was already uploaded in the pipeline (by another job or by an earlier step in
  the same job), Plombir Git logs a warning naming the earlier job instead of
  failing; `overwrite: true` suppresses the warning without deleting the earlier
  row, so if a newer upload has a shorter `retention-days` and expires first, an
  older still-live upload with the same name becomes visible again.
- `include-hidden-files` takes `true` or `false` (default `false`, matching
  GitHub Actions: files and directories whose names start with `.`, including
  `.git/` and `.env`, are excluded unless `include-hidden-files: true` is set;
  native `.plombir-git-ci.yml` `artifacts:` keeps including hidden files).
- `compression-level` takes `0`–`9` (accepted as a no-op; archives stay `tar`).
- A job may have multiple `actions/upload-artifact` steps (up to 128 artifacts
  per job) and may use `if: always()` or `if: failure()` to publish reports
  after a failed step. With an `id:`, `steps.<id>.outputs.artifact-id` holds the
  published artifact's numeric ID.

`actions/download-artifact` accepts exactly:

<!-- inventory: download-artifact-inputs -->
```text
name
pattern
path
merge-multiple
```

- Downloads are strictly scoped to non-expired artifacts of the **same pipeline**
  (no GitHub token is used). Cross-pipeline and GitHub-API inputs (`run-id`,
  `github-token`, `repository`, `artifact-ids`) are refused by name.
- `name` downloads the latest artifact with that exact name directly into `path`,
  failing the step if no such artifact exists in the pipeline.
- `pattern` matches artifact names with a linear glob (`*`, `?`, `[…]`, up to
  1024 bytes); zero matches succeed with no files downloaded. `name` and
  `pattern` cannot be used together.
- `path` defaults to the workspace root (`.`), accepts a leading
  `${{ github.workspace }}` prefix, and must stay inside the workspace. With an
  `id:`, `steps.<id>.outputs.download-path` holds the resolved destination path.
- `merge-multiple` takes `true` or `false` (default `false`). When a single
  artifact is downloaded (by `name` or a `pattern`/unfiltered download matching
  one artifact) or `merge-multiple: true`, files unpack directly into `path`
  (matching `actions/download-artifact` v8.0.2); multiple artifacts with
  `merge-multiple: false` unpack into `path/<artifact-name>`. On Windows runners,
  reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`)
  and trailing dots are refused for destination subdirectories and `path`
  components. On case-insensitive filesystems (macOS APFS, Windows NTFS), two
  artifacts whose names differ only in letter case (for example `dist` and
  `Dist`) map to the same `path/<artifact-name>` directory when
  `merge-multiple: false`, and later downloads overwrite colliding files.
- Downloads verify SHA-256 digests and require entry paths to match the
  declared archive root, including letter case. Directory headers for its
  ancestors are ignored. Symlink targets are checked within the archive.
  Absolute targets, leading `..` components that climb above its root and
  `..` after a normal component fail the step. Relative links such as
  `node_modules/.bin` entries and `libfoo.so -> libfoo.so.1` are supported.
  The destination (`into`) does not isolate files from existing workspace links.
  Hard links may target only regular files from the same archive, special files
  are refused, and hard limits apply (128 artifacts and 200 000 entries per step,
  100 000 entries per archive, unpacked bytes capped by `[ci].archive_max_mb` or
  4 GiB when unlimited).

## Expressions

`${{ … }}` is resolved in two different places, and the two support different
contexts.

**In values that reach the shell** — `run:`, any `env:` value, `with:`,
`working-directory`, and `actions/cache`'s `key` — these are available:

| Expression | Becomes |
|------------|---------|
| `github.ref` | `${CI_REF}` |
| `github.ref_name` | `${CI_REF_NAME}` — a branch or tag by its short name (`main`, `v1.2`); a pull request's `refs/pull/<n>/head` as it is. |
| `github.sha` | `${CI_SHA}` |
| `github.event_name` | `${CI_EVENT}` |
| `github.repository` | `${CI_REPOSITORY}` |
| `github.repository_owner` | `${CI_REPOSITORY_OWNER}` |
| `github.event.schedule` | `${CI_EVENT_SCHEDULE}` — the `- cron:` entry of a `schedule` run; empty for any other event. |
| `github.head_ref` | `${CI_HEAD_REF}` — the branch a pull request comes from; empty for any other event. |
| `github.base_ref` | `${CI_BASE_REF}` — the branch a pull request targets; empty for any other event. |
| `runner.os` | `${RUNNER_OS}` — `Linux` (including inside Linux containers), `macOS`, or `Windows`. |
| `github.event.action` | `${CI_EVENT_ACTION}` — activity type (`opened`, `synchronize`, `reopened`, `ready_for_review`, `published`, …); empty when the event has none. |
| `github.event.repository.full_name` | `${CI_EVENT_REPO_FULL_NAME}` — `<owner>/<name>` of the repository. |
| `github.event.pull_request.number` | `${CI_EVENT_PR_NUMBER}` — PR number (numeric in `if:` conditions). |
| `github.event.pull_request.title` | `${CI_EVENT_PR_TITLE}` — PR title (passed as data, never shell code). |
| `github.event.pull_request.body` | `${CI_EVENT_PR_BODY}` — PR description (truncated at 16 KiB, passed as data). |
| `github.event.pull_request.draft` | `${CI_EVENT_PR_DRAFT}` — whether the PR is a draft (boolean in `if:` conditions). |
| `github.event.pull_request.state` | `${CI_EVENT_PR_STATE}` — PR state (`open`, `closed`, `merged`). |
| `github.event.pull_request.head.ref` | `${CI_EVENT_PR_HEAD_REF}` — PR source branch name. |
| `github.event.pull_request.head.sha` | `${CI_EVENT_PR_HEAD_SHA}` — PR head commit SHA. |
| `github.event.pull_request.head.repo.full_name` | `${CI_EVENT_PR_HEAD_REPO_FULL_NAME}` — source repository `<owner>/<name>` for same-repo and public-fork PRs; empty (`null` in `$GITHUB_EVENT_PATH`) for private or deleted forks. |
| `github.event.pull_request.base.ref` | `${CI_EVENT_PR_BASE_REF}` — PR target branch name. |
| `github.event.pull_request.base.sha` | `${CI_EVENT_PR_BASE_SHA}` — PR base branch commit SHA. |
| `github.event.pull_request.base.repo.full_name` | `${CI_EVENT_PR_BASE_REPO_FULL_NAME}` — target repository `<owner>/<name>`. |
| `github.event.pull_request.user.login` | `${CI_EVENT_PR_USER_LOGIN}` — PR author's username. |
| `github.event.head_commit.id` | `${CI_EVENT_HEAD_COMMIT_ID}` — pushed head commit SHA. |
| `github.event.head_commit.message` | `${CI_EVENT_HEAD_COMMIT_MESSAGE}` — pushed head commit message (truncated at 16 KiB, passed as data). |
| `github.event.before` | `${CI_EVENT_BEFORE}` — previous ref SHA on `push` (all zeros for a new ref). |
| `github.event.after` | `${CI_EVENT_AFTER}` — new ref SHA on `push`. |
| `github.event.ref` | `${CI_EVENT_REF}` — full ref name (`refs/heads/…`, `refs/tags/…`) for `push` / `workflow_dispatch`. |
| `github.event.release.tag_name` | `${CI_EVENT_RELEASE_TAG_NAME}` — release tag name. |
| `github.event.release.name` | `${CI_EVENT_RELEASE_NAME}` — release title (passed as data). |
| `github.event.release.body` | `${CI_EVENT_RELEASE_BODY}` — release notes (truncated at 16 KiB, passed as data). |
| `github.event.release.draft` | `${CI_EVENT_RELEASE_DRAFT}` — whether the release is a draft (boolean in `if:` conditions). |
| `github.event.release.prerelease` | `${CI_EVENT_RELEASE_PRERELEASE}` — whether the release is a pre-release (boolean in `if:` conditions). |
| `env.NAME` | The variable's value where the step stands: the step's own `env:`, then what an earlier step wrote to `$GITHUB_ENV`, then the workflow's `env:` maps — the job's over the workflow's over the container's. |
| `secrets.NAME` | The secret: the environment's value when the job declares an environment that sets the name, the repository-wide one otherwise. Naming it is also what gives the step — and the job — the secret at all (see [Composite actions](#composite-actions)). |
| `matrix.NAME` | The variant's coordinate. |
| `inputs.NAME` | The dispatch or call input; a name the workflow does not declare is refused. |
| `github.event.inputs.NAME` | `${EVENT_INPUT_NAME}` — the `workflow_dispatch` input as text (`true`, not a boolean), empty in a run that was not dispatched. A name `workflow_dispatch` does not declare is refused, and so is a value holding `${{`, which would otherwise be read as an expression rather than as the text typed into the form. |

`matrix.db` and `secrets.MATRIX_DB` are two values, and so are an input and a
secret called `INPUT_<NAME>` or `EVENT_INPUT_<NAME>`: a job that names both reads
each where it names it. A script's own `$MATRIX_DB` is the secret there, in the
steps that name it, and nothing when nobody has set the secret.

**`$GITHUB_EVENT_PATH`** points to `event.json` in the job's step directory on
both the embedded runner and `plombir-git-runner` (protocol 13+). It carries
the exact same fields shown in the `github.event.*` rows above (`action`,
`repository`, `pull_request`, `head_commit`, `before`, `after`, `ref`,
`release`, `schedule`, `inputs`), with untrusted strings passed strictly as
data (never raw shell code) and `pull_request.head.repo` set to `null` for
private or deleted forks. External runners below protocol 13 are refused
(`426 Upgrade Required`) only for jobs whose runner-evaluated step or action
conditions reference a new `github.event.*` field; steps that only read
`${{ github.event.* }}` in `run:` or `env:` continue to run via server-supplied
`CI_EVENT_*`, while `$GITHUB_EVENT_PATH` on those older runners stays `{}` as
before. Step and action `if:` conditions read runner-protected `github.*` /
`CI_*` / `CI_EVENT_*` values (immune to `step.env` overrides) starting from
runner protocol 13. Any other `github.event.*` expression outside that table is refused by
name when the workflow is read.

**Between steps**, the runner resolves `steps.*` and `needs.*` — see
[Outputs](#outputs).

**In job fields resolved before a runner starts** — `name`, `runs-on`,
`container.image`, `environment`, `actions/upload-artifact`'s `name` and `path`
and `actions/cache`'s `path` — only the first six `github.*` above, plus
`matrix.NAME`, `inputs.NAME` and `github.event.inputs.NAME`; the two actions'
inputs also read `env.NAME`, as text. `secrets.`, and `env.` in the other
fields, have no value at that boundary; they are refused there by field and
expression rather than left in the configuration as literal `${{ … }}`. Of
`environment` that is its `name`; what `url` and `deployment` read is said with
[them](#environment).

### A value a run does not have

An input is empty in a run that was not given it — a `push` of a workflow that
declares it for `workflow_dispatch` — and so are a variable nobody set and a key
the variant's matrix does not have. The workflow still runs, and an empty value
costs at most the job it stands in:

| Where it is empty | What becomes of the job |
|-------------------|-------------------------|
| `name` | It is shown under its id. |
| `environment` | It has none: it reads no secret of an environment and waits for no approval. |
| `container`, or its `image` | It fails. GitHub runs it without a container; here that is the host of the runner, which a job written for a container does not reach by an empty value. |
| `runs-on`, or one label of the list | It fails; it does not wait for a runner. |
| `continue-on-error` | It fails. |
| the `name` or the whole `path` of `actions/upload-artifact` | It fails before its first step, where GitHub fails the upload. When what an earlier step does decides the upload, it fails where it stands, as on GitHub: the steps after it are skipped unless they ask for `failure()`, and the log says why. |
| the `key` or the whole `path` of `actions/cache` | It fails, in the same way. |
| `fromJSON` of it, in an `if:` | The job, or the step, that asks it fails. |

A service whose `image` comes out empty is not started and the job runs without
it, so `image: ${{ matrix.database }}` makes a service conditional; an `image`
written empty in the file is refused. Its `env` reads an empty text. With an empty
`username` or `password` its image is pulled without a login.

A secret nobody set is empty in the same places, in a service as in a step. In a
`run:`, an `env:` and a service the runner reads it, so `plombir-git-runner` of
0.5.0 and before still hands a service the text `${NAME}` for it.

A part of a value is no value either: `node:${{ inputs.tag }}`,
`environment: deploy-${{ inputs.target }}` and an artifact's
`path: ${{ inputs.dir }}/out` fail the job when what is left names no image, no
environment of the repository or no path in the workspace. The log of a job that failed this
way gives the field and the expressions without a value, and `continue-on-error`
does not excuse it. A job whose `if:` leaves it out is skipped as usual, so
`if: github.event_name == 'workflow_dispatch'` keeps one that needs its inputs
out of every other run. A deployment with `environment: ${{ inputs.target }}`
wants that `if:`: without it the job also runs on a push, with no approval to
wait for and with the secrets of the repository and its `CI_JOB_TOKEN`.

`vars.NAME` is read everywhere a workflow can write an expression — see
[Variables](#variables-vars). It is never `env.NAME`: a variable and an
environment variable of the same name are two different contexts.

Any unsupported expression fails the workflow, naming the site and the
expression — including a `${{` that is never closed.

### Values are text

What an expression reads — an input, a `vars.*` value, a `matrix.*` value, an
output of a step or of a needed job, the name of a branch — is put into `env:`,
`working-directory` and a service's fields once and as it is: a `${NAME}` inside
it is not read as a variable of the job.

A `run:` is a script. `${{ inputs.NAME }}` and `${{ matrix.NAME }}` are read there
from the environment by the shell, but an output — `steps.*`, `needs.*` — and a
`vars.*` value are written into the script itself, as on GitHub: one that
somebody else may have shaped belongs in the step's `env:`. A variable an
earlier step wrote to `$GITHUB_ENV`, read as `${{ env.NAME }}`, is the written
value, and one no step wrote is what the workflow's `env:` has.

Only `env.*` reads what a step wrote. `${{ inputs.note }}` is the input after an
`echo INPUT_NOTE=other >> "$GITHUB_ENV"` as before it, as on GitHub, and so are
`matrix.*` and `secrets.*`; `$INPUT_NOTE` in a later script is `other`. On
`plombir-git-runner` 0.5.0 and older such a line changes the expression too.

Unlike on GitHub, a written value is read from the environment and is never
code: a `$(…)` or a `;` in it is printed, and `run: ${{ env.CMD }}` does not run
a whole command that a step wrote — `eval "$CMD"` does. A script of another
language, and a quoted here-document that also reads an output, read no
variable, and nor does a document whose delimiter is more than letters, digits
and `_ - .`. There the value is written in only when it is made of letters,
digits, spaces and `_ - . / : @ + ,` and is not the line that ends the document;
with any other the step fails and names the expression. Hand it over in the
step's `env:`.

A `plombir-git-runner` below protocol 10 is handed the script with the
workflow's values, whatever a step wrote; `$NAME` is the written value on every
runner.

The value arrives however the script quotes the expression. In single quotes
and in a here-document with a quoted delimiter (`<<'EOF'`) a shell reads no
variable, so the script is stored with the quotes closed around the reference,
or with the document open and everything else in it escaped. Inside `bash -c
'…'` the value becomes part of the inner script and is run as code, as on
GitHub: pass it through `env:`. A script whose quoting cannot be followed keeps
its references, and prints a line at its start saying that one in quotes stays
the name of its variable.

A step whose `shell:` is another language — `python`, `pwsh`, or a command line
of your own that ends in one, such as `node {0}` — reads no `${NAME}` at all.
There the values are written into the script itself, and so they are in a
quoted here-document that also reads an output. A secret would be stored with
the script, so `secrets.*` is refused in both, by name: hand it over in the
step's `env:`.

**A value that could be code is not written into such a script.** Only letters
and digits of any alphabet, spaces and `_ - . / : @ + ,` are. With any other
character in it — a quote, a backslash, `$`, `%`, `` ` ``, a bracket, `;`, `#`,
`=`, `<`, `>`, `&`, `|`, a line break — or when it is the line that ends the
here-document, the value would be read as part of the program, so the job fails
before it starts and its log names the expression and the step. The other jobs
are not affected, and neither is a job its `if:` skips. Hand such a value over
in the step's `env:` and read the variable with the language's own means:

```yaml
on:
  workflow_dispatch:
    inputs:
      title:
        type: string
jobs:
  greet:
    runs-on: ubuntu-latest
    steps:
      - shell: python
        env:
          TITLE: ${{ inputs.title }}
        run: |
          import os
          print(os.environ["TITLE"])
```

Two things are still written into the script as they are, as on GitHub: a
`vars.*` value, which those who configure the repository set, and an output —
`steps.*`, `needs.*` — which the runner puts there. Where somebody else may have
shaped an output, use `env:` for it as well. A script that holds a NUL is not
run, wherever it is from.

A here-document handed to another program — `python - <<'EOF'` — is still the
shell's: it reads the value from a variable, and the program then finds it in
its source. Use `env:` there too.

Every job has the variable `PLOMBIR_GIT_DOLLAR`, which is a `$`: it is how such
a value travels to the runner. The name is the runner's own: a workflow that
sets it — in an `env:` of any level or as a matrix key — or reads
`env.PLOMBIR_GIT_DOLLAR` is refused, and so is one that does either with a name
that starts with `PLOMBIR_GIT_WRITTEN_`, in which a script reads what a step
wrote to `$GITHUB_ENV`, or with `PLOMBIR_GIT_GIVEN_`, in which it reads an
expression whose variable the step's own `env:` covers, a step wrote to
`$GITHUB_ENV`, or shares its name with a secret of the job. A new secret or repository variable cannot be called
`PLOMBIR_GIT_DOLLAR`, and one stored before the name was reserved does not
replace it. A new secret cannot have a name with one of the two prefixes either;
one stored before can still be given a new value, for the native jobs that read
it. In the `key` of `actions/cache` a `$` of an input, a `vars.*` value, a `matrix.*` value or a
branch name is written `%24`, and a `%` is written `%25`, whether the key reads
the value itself or through `env.*`.

An output is put into its field by the runner, and `plombir-git-runner` keeps it
text from runner protocol 8. An older runner is not handed a job whose `env:` or
`working-directory` takes `steps.<id>.outputs.*` or `needs.<job>.outputs.*`
and takes the next job it can run instead; with none behind it, its poll is
answered `426`, naming the job. The job waits for a newer runner, and its log
says which one to upgrade.

## Variables (`vars.*`)

`${{ vars.NAME }}` is a configuration variable of the repository, or of the
organization that owns it — a value that is not a secret: a region, a
deployment URL, a feature flag. A repository's variable overrides its
organization's of the same name, as on GitHub. An organization being deleted
stops configuring its repositories at once, and both kinds are removed with
their owner.

They are set by a repository's administrators under **Settings → CI
variables** (`PUT /api/v1/repos/{owner}/{name}/actions/variables/{NAME}`) and
by an organization's administrators on the organization page
(`PUT /api/v1/orgs/{name}/actions/variables/{NAME}`). A name is
`[A-Z_][A-Z0-9_]*`, at most 100 characters, does not start with `GITHUB_` and
is not `PLOMBIR_GIT_DOLLAR`; `vars.region` and `vars.REGION` are the same
variable. A value holds 1 to 49 152 bytes, is shown back to the administrators
who set it, and is printed by a job like any other text — a credential belongs
in a [secret](ci.md#secrets-and-workload-identity).

The values are filled in when the workflow is read, as if its author had
written them:

```yaml
on: push
jobs:
  deploy:
    runs-on: ${{ vars.DEPLOY_RUNNER }}
    if: vars.DEPLOYS_ENABLED == 'true'
    env:
      REGION: ${{ vars.REGION }}
    steps:
      - run: ./deploy --region "$REGION" --url "${{ vars.DEPLOY_URL }}"
```

- in text — `run:`, `env:`, `with:`, `runs-on`, `container`, `services` — the
  value as written; a name nobody set [is empty](#a-value-a-run-does-not-have), and a `${NAME}` in the value is
  no reference to a variable or a secret of the job
  (see [Values are text](#values-are-text));
- inside an expression or an `if:` — a string literal, so a value never becomes
  operators of the condition;
- a value that holds `${{` is refused when a workflow reads it: here it would
  become an expression of its own, where GitHub inserts it as text.

A run reads the variables as they are when it is triggered; changing one does
not change a run that already exists.

## Permissions

`permissions:` says what a job's `CI_JOB_TOKEN` may do — at the root for every
job, on a job for that job alone:

```yaml
on: push
permissions:
  contents: read
jobs:
  publish:
    permissions:
      contents: read
      packages: read
      id-token: write
    steps:
      - run: ./publish-with-workload-identity.sh
```

The token here is narrower than GitHub's `GITHUB_TOKEN` to begin with: it reads
the repository (`contents`) and its packages (`packages`), and nothing else. So:

| Scope | `none` | `read` | `write` |
|-------|--------|--------|---------|
| `contents` | the token cannot read the repository | ✅ the default | ❌ refused |
| `packages` | the token cannot read packages | ✅ the default | ❌ refused |
| `id-token` | ✅ the default — no workload identity | same as `none` | ✅ `CI_OIDC_TOKEN_URL` is set and the token may be exchanged there |
| every other GitHub scope | accepted, changes nothing | accepted, changes nothing | ❌ refused |

- `read-all` is `read` on every scope; `write-all` and any other `write` but
  `id-token`'s are refused when the workflow is read, naming the scope: the
  token cannot push, release or comment, and a workflow that relies on it
  should fail there rather than halfway through. Push with a deploy key or a
  token kept in a secret.
- A workflow that declares nothing gets GitHub's restricted default —
  `contents: read`, `packages: read`, no `id-token`. A job declaring its own
  `permissions:` replaces the workflow's, and a scope it does not name is
  `none`, as on GitHub.
- A job a [reusable workflow](#reusable-workflows) brings never gets more than
  the calling job declares, scope by scope.
- `/api/v1/ci/oidc/token` answers only a token that carries `id-token: write`.
  A native `.plombir-git-ci.yml` job has no `permissions:` and keeps both its
  read access and its workload identity.
- A fork's pull request runs only once a maintainer approves its head commit
  on the pull request page — a new push needs a new approval — and then with
  what the workflow declares, its secrets included.
  The merge queue requires that same explicit approval, including when no CI
  workflow is configured. Enqueueing a fork does not approve it. Before each
  queue pass, the approved commit must still match the head and the approver
  must still be an active human with write access to the base repository.
  Otherwise the entry fails and any previous merge-group pipeline is canceled;
  approve the current head and enqueue it again. A successful earlier pipeline
  does not replace this check.
  Auto-merge also checks that approval immediately before merging and waits
  pending when the current fork head lacks it, including after a new push.
- An open pull request imported from a fork has its head in a branch of this
  repository, `pr-<number>/<branch>`. That code is held the same way: its
  pull request, a push to the branch, a schedule and a run by hand wait until a
  maintainer approves the exact commit.
- A pipeline that exists already is asked again when somebody retries it, plays
  a manual job or approves a deployment. The approval has to be of the commit
  in that pipeline and still hold: when the maintainer who gave it has lost
  write access, the answer is `409` until another one approves.

## Defaults

```yaml
name: CI
on: push
defaults:
  run:
    working-directory: server
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: cargo build
```

`run.working-directory` and `run.shell` are honoured; a job's own
`defaults.run` overrides the workflow's, and a step's `working-directory` /
`shell` overrides both. See [Steps](#steps) for the shells.

## Containers

```yaml
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
      env:
        RUSTFLAGS: -D warnings
    steps:
      - run: cargo build
```

`container: rust:1.75` is the same as a mapping with that `image` alone.

`image` is the image the job runs in, and `env` becomes the container's
environment — job and workflow `env:` override it, which is the precedence
Actions uses. `options` is refused. A `HEALTHCHECK` of the image is not run, and neither
is its `ENTRYPOINT`, as on GitHub; the image [needs `sh`](ci.md#image).

Whether a job may run at all depends on the instance. Docker execution, host
execution and external runners are all off by default, so a default instance
runs no job until the operator enables one of them. With Docker on, every job
wants an image: its own `container.image`, or the one the operator gave a label of
its `runs-on:` (`[ci]` `label_images`, see
[An image for a label](ci.md#an-image-for-a-label)). A workflow with
`runs-on: ubuntu-latest` and no `container:` runs unchanged then.

## Services

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    container:
      image: postgres:16
    services:
      postgres:
        image: postgres:16
        env:
          POSTGRES_PASSWORD: ${{ secrets.PG_PASSWORD }}
        options: >-
          --health-cmd pg_isready
          --health-interval 5s
          --health-retries 20
    steps:
      - run: pg_isready -h postgres
```

Every key under `services:` is a container the runner starts before the job's
first step and removes after its last one. `cache: redis:7` is the same as a
mapping with that `image` alone. The job gets a Docker network of its
own; each service joins it under its key, and a job in `container:` joins it
too, so `postgres:5432` reaches the service above. A job that runs on the host
reaches a service through `ports:` instead, at `localhost:<port>`:

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: self-hosted
    services:
      cache:
        image: registry.example.com/acme/redis:7
        credentials:
          username: ci-bot
          password: ${{ secrets.REGISTRY_TOKEN }}
        ports:
          - 6379:6379
        options: --health-cmd "redis-cli ping"
    steps:
      - run: redis-cli -h localhost -p 6379 ping
```

| Key | Type | Meaning |
|-----|------|---------|
| `image` | string | The service's image. Pulled with the operator's registry setup and the same image rules as `container.image`; `${{ matrix.* }}` and `${{ secrets.* }}` are read. |
| `env` | map string→string | The service's environment. `${{ secrets.* }}` is filled in by the runner from the job's own secrets and never reaches a command line. |
| `ports` | list | `<container port>` or `<runner port>:<container port>`, optionally `/tcp` or `/udp`. Published on the runner's **loopback only**; an address in front is refused. Without a runner port Docker picks one, and the job cannot learn which: see below. |
| `credentials` | `{ username, password }` | A registry login for this image. The pull runs with a Docker configuration holding just that login, removed right after; the operator's own login is never changed. |
| `options` | string | Health-check flags only: `--health-cmd`, `--health-interval`, `--health-timeout`, `--health-retries`, `--health-start-period`, `--health-start-interval`. |

A job that runs on the host has to name the runner port, `- 5432:5432`. With
`- 5432` alone Docker picks a free port, and nothing tells the job its number:
`${{ job.services.<id>.ports['5432'] }}` is refused when the workflow is read.
Two jobs that name one port cannot run on one machine at the same time; the
second fails before its first step. A job in `container:` needs no `ports:` at
all.

Before the first step the runner waits until every service whose image or
`options:` declares a health check reports **healthy**, for at most five minutes.
A service that turns unhealthy, stops, or is not healthy in time fails the job
before any step runs, with the end of the service's log. A service with no
health check is waited for only until it is running — the same rule GitHub
uses, so give a database its `--health-cmd`.

A service runs in the job's sandbox: the operator's pid, memory and CPU limits,
`no-new-privileges`, never privileged, no Docker socket, no workspace mount. It
keeps the few capabilities an official database image's entrypoint needs to
take ownership of its data directory and drop to its own user (`CHOWN`,
`DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID`, `KILL`, `NET_BIND_SERVICE`);
everything else is dropped.

The services and their network go when the job does — after its last step, on a
timeout, on a cancellation — and so does the storage Docker made for the
`VOLUME`s of their images and of the job's own. A runner that dies with a job in hand leaves them
behind, and the next job with services on the same machine removes them first.

Services need Docker. The built-in runner refuses a job with `services:` when
`ci.docker_enabled` is off, naming the services; an external runner without a
reachable Docker daemon fails the job the same way, and a runner too old to
start services is never handed such a job.

| Key | Why it is refused |
|-----|-------------------|
| `volumes` | A bind mount is a way into the runner's filesystem, and a named volume outlives the job. |
| `options` other than the health-check flags | Any other `docker run` flag — `--privileged`, `--network`, `-v`, `--cap-add` — could undo the sandbox, the reason `container.options` is refused. |
| `services` on a job that calls a reusable workflow | The called workflow's jobs carry their own `services:`. Refused by name like every other key [a call cannot carry](#reusable-workflows). |
| `${{ steps.* }}` or `${{ needs.* }}` in a service's `image`, `env` or `credentials` | A service starts before the job's first step; the runner fills these in between steps, never into a container that is already running. |

## Matrix

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os:
          - ubuntu-latest
          - macos-latest
        features:
          - default
          - all-features
    steps:
      - run: cargo test --features ${{ matrix.features }}
```

Values must be strings, numbers or booleans. The rules of the expansion itself
(naming, the `MATRIX_*` variables, the 256-variant cap) are the native format's
and are documented under [Matrix](ci.md#matrix); `matrix.NAME` reads a
variant's coordinate in `runs-on`, `container.image`, `environment` and the
job's `if:`, also for a key such as `node-version` that is no variable name.

The variants are made in GitHub's order: that of the file, the last dimension
changing fastest, and what `include` adds at the end. Above, with a second dimension
`os: [linux, mac]` under `features`, that is `default` on `linux`, `default` on
`mac`, then `all-features`. The name of a variant lists its coordinates by the
alphabet all the same.

A value may read `github.*`, `inputs.*`, `github.event.inputs.*` and `vars.*`:
`ref: ["${{ github.ref_name }}", dev]`. An input with nothing around it keeps its
type, so a `number` or a `boolean` of `workflow_call` is one in `matrix.NAME`,
and `exclude` matches it with the number in the file. Any other expression — `secrets.*`,
`env.*`, `needs.*` outside `fromJSON` — has no value when the variants are made
and is refused by name.

### `include` and `exclude`

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      max-parallel: 2
      matrix:
        os: [linux, mac]
        node: [18, 20]
        exclude:
          - os: mac
            node: 18
        include:
          - os: linux
            node: 20
            coverage: true
          - os: windows-wsl
            node: 20
    steps:
      - run: npm test
```

GitHub's rules, exactly: the dimensions multiply out; `exclude` drops every
combination one of its entries matches, and a partial match is enough; then
each `include` entry is added to every original combination none of whose
dimension values it would overwrite (values an earlier `include` added may be
overwritten), and an entry that fits no combination becomes one of its own.
The 256-variant cap counts what `include` adds. Entries are mappings of
strings, numbers and booleans.

### A matrix from an input or a variable

```yaml
name: CI
on:
  workflow_dispatch:
    inputs:
      packages:
        type: string
        default: '["api", "web"]'
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        package: ${{ fromJSON(inputs.packages) }}
        node: ${{ fromJSON(vars.NODE_VERSIONS || '[20, 22]') }}
    steps:
      - run: make test PACKAGE=${{ matrix.package }} NODE=${{ matrix.node }}
```

The whole matrix, one dimension, `include` or `exclude` may be an expression over
`inputs.*`, `github.event.inputs.*`, `vars.*` and `github.*`, with nothing around
it. A value keeps the type the JSON gives it. What it comes to is checked like a
matrix in the file, and when it is not one — empty, not JSON, the wrong shape,
more than 256 variants — that one job fails with the reason in its log and the
others run. A job whose own `if:` is false is skipped before that, unless the
`if:` reads the matrix. An expression over anything else, `secrets.*` for one, is
refused by name when the file is read.

### A matrix from a needed job's outputs

```yaml
name: CI
on: push
jobs:
  setup:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.list.outputs.matrix }}
    steps:
      - id: list
        run: echo 'matrix={"package":["api","web"]}' >> "$GITHUB_OUTPUT"
  test:
    runs-on: ubuntu-latest
    needs: setup
    strategy:
      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}
    steps:
      - run: make test PACKAGE=${{ matrix.package }}
```

The whole matrix, one dimension, `include` or `exclude` may be
`${{ fromJSON(needs.<job>.outputs.<name>) }}` — that expression and nothing
around it, naming a job this one lists under `needs:`. Such a job cannot be
expanded when the workflow is read: until its stage is reached the pipeline
shows it as one pending job under its own name, which is then replaced by its
variants, in the same place. An external runner is handed them after the jobs of
that stage that were there before. What the needed job left is checked like a matrix in the file; when
it is not one — empty, not JSON, the wrong shape, more than 256 variants — that
job fails with the reason in its log, and the pipeline fails with it. With
`if: always()` or `failure()` the variants are made after another job it needs
failed or was skipped as well; when the job the matrix is read from was skipped,
there is nothing to make them of, and the job is skipped.

### `fail-fast` and `max-parallel`

- `fail-fast` — `true` unless the workflow says `false`, as on GitHub: once a
  variant fails, the variants of the same job that have not finished are
  canceled, with a line in their log saying which one failed. A variant that
  fails under the job's `continue-on-error: true` does not trigger it; one that
  could not be started does, whatever `continue-on-error` says.

The job's `continue-on-error` may read the variant, as in GitHub's own example:
an experimental leg that is allowed to fail without failing the pipeline or
canceling its neighbours.

```yaml
name: CI
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    continue-on-error: ${{ matrix.experimental }}
    strategy:
      matrix:
        toolchain: [stable]
        experimental: [false]
        include:
          - toolchain: nightly
            experimental: true
    steps:
      - run: cargo +${{ matrix.toolchain }} test
```

It may read `matrix.*`, `inputs.*`, `github.event.inputs.*` and the `github.*`
values job fields read; anything else (`secrets.*`, `steps.*`) is refused by job
and expression when the file is read, and a variant whose value is not `true`
or `false` is refused by job name when the pipeline is written.
- `max-parallel` — at most that many variants of the job are handed to
  runners at once; the next one waits until one of them finishes. Any whole
  number from 1 is taken; one past the 256 variants limits nothing. The built-in
  runner runs the jobs of a stage one after another anyway.

Both must be literal values: an expression has no value when the graph is
written, and is refused by name.

## Concurrency

```yaml
name: Deploy
on: push
concurrency:
  group: deploy-${{ github.ref }}
  cancel-in-progress: true
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh
```

`group` and `cancel-in-progress` are the two keys. A text in place of the block is
the group alone: `concurrency: deploy-${{ github.ref }}` is the block above without
`cancel-in-progress`. A job may have a [group of its own](#the-group-of-a-job).

`group` additionally
understands `${{ github.workflow }}`, so the canonical GitHub group
`${{ github.workflow }}-${{ github.ref }}` works.

It also reads the run's [inputs](#workflow_dispatch-and-workflow_call-inputs),
`inputs.NAME` and `github.event.inputs.NAME`, and `vars.NAME`, so one deploy
per environment is the usual

```yaml
on:
  workflow_dispatch:
    inputs:
      environment:
        type: choice
        options: [staging, production]
concurrency:
  group: deploy-${{ inputs.environment }}
  cancel-in-progress: false
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh ${{ inputs.environment }}
```

A dispatch with `staging` and one with `production` run side by side; of two with
`staging` the second waits for the first. In a run that was not dispatched the input is
`''`, as on GitHub, so every push shares the group `deploy-`. A group that comes
out empty altogether — `group: ${{ inputs.environment }}` on a push — is refused,
as on GitHub, and so is the workflow: `${{ inputs.environment || 'none' }}` gives
such a run a group of its own. An input the
workflow does not declare is refused by name, as in `if:`, and so is an input
value that holds `${{`. A group may compute its value —
`deploy-${{ inputs.environment || 'staging' }}` — from these names and the
`github.*` above. Whether a pull request is a draft is a boolean here, as in an `if:`:
`${{ github.event.pull_request.draft && 'draft' || 'ready' }}`.

The recipe GitHub gives for cancelling superseded pull-request runs works as
written:

```yaml
on: [push, pull_request]
concurrency:
  group: ${{ github.workflow }}-${{ github.head_ref || github.ref }}
  cancel-in-progress: true
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: make test
```

A pull request is grouped by the branch it comes from, so a new push to it
cancels the run for the old head; a push to a branch, where `github.head_ref`
is `''`, is grouped by its ref.

Without `cancel-in-progress: true` a run whose group is busy waits, `pending`,
until the one before it has finished, and its page names the pipeline it waits
for. As on GitHub, one run waits at most: a newer one takes the place of the one
that waited, which is `canceled` with the reason in the log of its jobs. A run of an
older commit that starts late does not take the place of a newer one of the same event,
nor cancel it.
The name of a group is compared without regard to case. A run that stopped at an approval
still holds its group. A run also waits until the jobs of a canceled one have
really stopped, on a registered runner for five minutes at most
([details](ci.md#concurrency)). GitHub's `queue:` is not supported and is refused by name.

`cancel-in-progress` may be an expression over the names `group` reads, so a push to a
release branch waits for the run before it and one to any other branch cancels it:

```yaml
on: push
concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: ${{ !contains(github.ref, 'release/') }}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: make test
```

It is read when the run is triggered and says what the new run does to the one before.
It has to give `true` or `false`, as a boolean or as the text `vars.NAME` and
`github.event.inputs.NAME` are, in lower case, in capitals or as `True` and `False`;
anything else refuses the workflow, naming the key. That includes nothing at all: a
boolean input is `''` in a run that was not dispatched, and
`${{ inputs.cancel || false }}` gives such a run a value. `success()` and the other
functions that ask how jobs have ended belong to an `if:`, and are refused here and in
`group`.

A group that still contains an unresolved expression after substitution is
refused: left alone it would be one literal group shared by every ref of the
repository, which under `cancel-in-progress` is a standing order to cancel
whatever else is running.

### The group of a job

`concurrency:` of a job makes only that job wait, and the rest of its pipeline runs:

```yaml
name: Site
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: make test
  deploy:
    needs: test
    strategy:
      matrix:
        region: [eu, us]
    concurrency:
      group: site-${{ matrix.region }}
      cancel-in-progress: ${{ github.ref != 'refs/heads/main' }}
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh ${{ matrix.region }}
```

- The names are those of the groups of pipelines: a job in the group `site` and a
  pipeline in the group `site` wait for each other. A job comes to its group when it
  could start, after the jobs it needs and its `if:`, and not when its pipeline is
  created.
- One job or pipeline of a group is at work and one waits at most. A newer one takes
  the place of the one that waited. With `cancel-in-progress` it also cancels the one
  at work: a job alone, or a pipeline whole.
- A job of an older commit that comes to its group after one of a newer commit, or after
  a pipeline of it, is `canceled` and leaves the newer one alone, however long its own
  pipeline has been there. That is of the same branch, tag or pull request and the same
  event; a run that a person starts or retries takes its place whatever its commit is.
- A job canceled by its group is `canceled`, with the reason in its log, and for the
  jobs that need it `needs.<job>.result` is `cancelled`: they are skipped unless their
  `if:` says otherwise, as with `always()`. The other jobs of the pipeline go on. The
  pipeline ends `canceled` if nothing in it failed: it opens no required status check,
  and neither auto-merge nor the merge queue takes it for a success.
- `group` and `cancel-in-progress` read `github.*`, `inputs.*`, `vars.*`, `needs.*`,
  `matrix.*` and `strategy.*`, once, when the job comes to its group. `env.*` and
  `secrets.*` are refused by name, as is a job that `needs:` does not list. If the
  group then comes out empty or longer than 255 characters, or `cancel-in-progress`
  gives neither `true` nor `false`, that job fails with the reason in its log.
- Jobs that could start at the same moment come to their group in the order of the
  file, those of a called workflow where the call stands, and variants in the order of
  their matrix.
- Every variant of a matrix comes to its group by itself. Of four variants of one
  group the first runs, then the last, and the two between them are canceled. A
  `matrix.NAME` in the group lets them all run.
- A job that waits for an approval holds its group from then on. It can be approved
  while others of its pipeline run, or wait for that group.
- A job whose group is the one its own pipeline holds could never start, and fails
  with the reason. So does a job that would close a circle: its pipeline holds the
  group `a` and it waits for `b`, whose holder waits for `a`.
- A job that waits is `pending`, and its page names the pipeline it waits for. A
  retry is a new pipeline, and its job goes to the end of the queue.
- On a job that calls a [reusable workflow](#reusable-workflows) the key is refused.
  The jobs of the called workflow may have groups of their own, with its `inputs.*`.

## Reusable workflows

A job may call another workflow **in the same repository**:

<!-- example: reusable-caller -->
```yaml
name: Release
on: push
jobs:
  build:
    uses: ./.gitea/workflows/build.yml
    with:
      profile: release
    secrets: inherit

  publish:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - run: ./publish.sh
```

<!-- example: reusable-callee build.yml -->
```yaml
name: Build
on:
  workflow_call:
    inputs:
      profile:
        description: Cargo profile
        type: string
        default: debug
jobs:
  compile:
    runs-on: ubuntu-latest
    steps:
      - run: cargo build --profile ${{ inputs.profile }}
```

The rules:

- `uses:` must be `./<workflow directory>/<file>` — `./.gitea/workflows/<file>`,
  or `./.forgejo/workflows/<file>` / `./.github/workflows/<file>` in a repository
  read from that directory.
  A repository-local path with no subdirectory and no `..`; a call into the
  other directory is refused by name, since that directory is not read. A remote
  `owner/repo/.gitea/workflows/x.yml@ref` is refused; there is no fetcher for it.
- The called file must declare `on: workflow_call`, and its inputs are checked
  against `with:` — an undeclared input, a missing required one and a wrong type
  are all refusals. A `workflow_dispatch` input of type `number` may be passed on
  to a `number` as well as to a `string`; GitHub, for which it is a text, refuses
  the first. One left blank is no number, and fails the call. An input of any other type is a text here too, whatever it spells.
- A `with:` reads `inputs.*`, `github.event.inputs.*`, `vars.*` and `github.*`,
  alone or inside a text: `tag: ${{ vars.CHANNEL }}-${{ github.ref_name }}`. Any
  other expression, `needs.*` and `secrets.*` among them, is refused by name. An
  expression with nothing around it keeps its type, so
  `dry-run: ${{ github.event_name != 'push' }}` is a `boolean`. A variable is a
  text, and `jobs: ${{ fromJSON(vars.JOBS) }}` is how a `number` or a `boolean` is
  read out of one. `github.event.pull_request.number` is a `number`, and
  `github.event.pull_request.draft`, `github.event.release.draft` and
  `github.event.release.prerelease` are `boolean`s, as in an `if:`; an input that takes a
  text gets any of them as one. When a value of this run is not what the input takes — a
  variable nobody set, given to a `number` — every job of that call fails with
  the reason in its log, and the other jobs are not affected.
- `with: target: ${{ inputs.target }}` hands on an input of the caller, its name in
  any case, and `${{ github.event.inputs.target }}` one of the dispatch that started
  the run, as text; what was typed for a `number` may be given to a `number` from
  either. In a run that has no such input — a `push` of a workflow that declares
  it for `workflow_dispatch` — it is empty, and a `string` gets the empty text, not
  its `default`. A `number` or a `boolean` cannot be given one, and GitHub refuses
  the call: here every job of that call fails with the reason in its log, and the
  other jobs of the run are not affected. Leave the call out of such a run with
  `if: github.event_name == 'workflow_dispatch'` on the calling job. An input the
  caller does not declare is refused by name.
- `secrets:` accepts only `inherit`. Repository secrets are already scoped to
  every job, so named remapping would be a promise with no mechanism behind it.
- The called workflow may not declare `concurrency:` at its top — declare it in the
  caller, where the pipeline it would govern actually exists. Its jobs may have
  [groups of their own](#the-group-of-a-job).
- Nesting is capped at four levels, and a cycle is refused by name.
- Called jobs are flattened into the caller as `<caller job>/<called job>`, and a
  `needs:` on the calling job becomes a dependency of the called workflow's root
  jobs.
- The calling job's [`if:`](#if) decides the whole call: while it is false, every
  job of the called workflow is `skipped`, one that says `always()` included. It
  is read in the caller's own file — `needs.*` and the status functions speak of
  the caller's `needs:`, `inputs.*` of the caller's inputs — and, as for any job,
  one without a status function means `success() && <condition>`. Through nested
  calls every `if:` on the way has to hold. `env.*` and `matrix.*` have no value
  there and are refused by name. A called job's row shows the conditions joined:
  `(<caller's>) && (<its own>)`.
- A called job's own `if:` is read in the called file, and its status functions
  speak of that file's jobs alone. A job without `needs:` there needs nothing,
  even while it waits for the caller's `needs:`: the status functions answer as
  for any job without `needs:`, and `needs.*` is refused. To run after a failure
  in the caller's file, put the condition on the calling job.
- To the jobs that need it, and to their status functions, a calling job is one
  job: it failed when one of the jobs it brought failed, and was skipped when all
  of them were. One skipped by its own `if:` beside others that ran skips nothing.
- `needs: <calling job>` waits for the jobs the call brings, and
  `needs.<calling job>.result` says how the call ended, by that same rule.
  `needs.*.result` counts the call once, not each of its jobs.
- `on.workflow_call.outputs` of the called file says what the call leaves, and
  `needs.<calling job>.outputs.NAME` reads it. Each output has a `value` and an
  optional `description`; the `value` is text with
  `${{ jobs.<job>.outputs.NAME }}` and `${{ jobs.<job>.result }}` of the called
  file's jobs. Anything else in it, and a job that file does not have, is refused
  by name. A nested call is a job of that file too. An output nobody left is
  empty, and so is every output of a call that was skipped; one that failed or
  was cancelled leaves what its jobs had left by then. Together the outputs of a
  call, names and values, may come to 1 MiB, as those of a job; a job that needs a
  call past it fails, and its log says so.
- A calling job takes `uses`, `with`, `secrets`, `name`, `needs`, `if` and
  `permissions`. `runs-on`, `environment`, `env`, `timeout-minutes`,
  `continue-on-error`, `container`, `services`, `defaults`, `outputs` and `steps`
  are refused as `jobs.<job>.<key>`: the call has no steps or runner of its own to
  apply them to, and dropping one would drop, for one, the approval an
  `environment:` asks for. Set them on the called workflow's jobs. An empty
  `env: {}`, `services: {}`, `outputs: {}` or `steps: []` asks for nothing and
  passes.
- `strategy` on a calling job is refused too: a matrix of calls, which GitHub
  runs, is not supported here. Write one calling job per variant.

## When a workflow is refused

Every rule on this page is checked when the pipeline is triggered, and the
refusal is a client error naming `<workflow directory>/<file>` and the offending
job, key or expression. `git push` output, the API response and the UI all show
the same text.

A refused workflow produces **no** pipeline — not a partial one. If a workflow
you expected has not run and there is no error in sight, check that the event
you are waiting for is one of the five above, and that the `on:` filters match
the ref and the paths you changed.
