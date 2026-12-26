# Plombir Git — Architecture

Plombir Git is a self-hosted Git platform written in Rust, organized as a single
Cargo workspace. This document describes the high-level architecture, the
technology choices, and the design of the core subsystems.

> Plombir Git is a fork of [IronForge](https://github.com/lengyuqu/ironforge);
> see [NOTICE](NOTICE) for provenance.

---

## 1. Goals

- **Lightweight** — small memory footprint and a single-binary deployment.
- **Full-featured** — repositories, users/organizations, issues, pull
  requests, code review, wiki, LFS, CI/CD, and registries.
- **Standard Git** — the Git Smart Protocol (V1 + V2) over both HTTPS and SSH.
- **Portable** — Linux and macOS; pure-Rust dependencies wherever practical to
  keep cross-compilation and container images small.

---

## 2. System overview

```
┌─────────────────────────────────────────────────────────┐
│                        Clients                           │
│   git CLI (SSH / HTTPS)  ·  Web browser  ·  REST API      │
└──────────┬──────────────────────┬───────────────────────┘
           │ SSH (russh)          │ HTTPS (axum)
           ▼                      ▼
┌─────────────────────────────────────────────────────────┐
│                   Protocol adapters                       │
│  ┌──────────────┐  ┌──────────────┐  ┌───────────────┐   │
│  │ SSH handler  │  │ HTTP handler │  │ REST API      │   │
│  │ upload-pack  │  │ info/refs    │  │ /api/v1/...   │   │
│  │ receive-pack │  │ upload-pack  │  │ + WebSocket   │   │
│  └──────┬───────┘  └──────┬───────┘  └──────┬────────┘   │
└─────────┼─────────────────┼─────────────────┼───────────┘
          │                 │                 │
          ▼                 ▼                 ▼
┌─────────────────────────────────────────────────────────┐
│                      Core (rg-core)                       │
│  Repository · User/Org/Team · Issue · PullRequest         │
│  Wiki · LFS · Webhook · Review · Notification · Registry   │
└─────────────────┬───────────────────────┬───────────────┘
                  │                       │
        ┌─────────┴────────┐    ┌────────┴────────┐
        ▼                  ▼    ▼                 ▼
┌──────────────┐  ┌──────────────┐  ┌──────────────────────┐
│ Git data     │  │ Persistence  │  │    CI/CD engine      │
│ (gix + git   │  │ (SeaORM:     │  │  (rg-ci): pipelines, │
│  CLI gateway)│  │  SQLite/PG/  │  │  jobs, runners,      │
│ objects/refs │  │  MySQL)      │  │  artifacts, logs     │
└──────────────┘  └──────────────┘  └──────────────────────┘
```

---

## 3. Technology choices

| Concern | Choice | Notes |
|---------|--------|-------|
| Async runtime | tokio | De-facto standard for async Rust |
| HTTP framework | axum 0.8 on hyper 1 | tokio-native, strong ecosystem |
| SSH server | russh 0.51 | Pure-Rust SSH2, server-side support |
| Git objects | gix (gitoxide) 0.84 + `git` CLI gateway | Pure Rust where available; a `GitCommandGateway` covers pack / rebase / archive / some diff & GPG paths not yet in gix |
| ORM | SeaORM 1.1 | Async, built-in migrations; SQLite / PostgreSQL / MySQL selected at runtime by the `database_url` scheme |
| Auth | argon2 + jsonwebtoken | Password hashing + JWT; PAT / MFA / SSO on top |
| TLS | rustls + tokio-rustls | No OpenSSL dependency |
| Serialization | serde (json / toml) | — |
| Logging | tracing + tracing-subscriber + tracing-appender | Structured logs, rotating file output |
| CLI | clap 4 | Derive API |
| Frontend | SvelteKit 5 (adapter-static, SPA) | Small bundle, deployed as static assets |

### Why gix + a CLI gateway

A pure-Rust Git library keeps cross-compilation and image size small, but the
**server-side** Smart Protocol (upload-pack / receive-pack, pkt-line, sideband,
packfile encode/decode) is implemented in `rg-git` directly. Operations that
`gix` does not yet cover well are delegated to the system `git` binary through a
single `GitCommandGateway`, so the fallback surface is explicit and easy to
retire over time.

### Why a runtime-selected database

`rg-db` enables the SQLite, PostgreSQL, and MySQL `sqlx` backends together, so
an operator chooses the database purely by the `database_url` scheme
(`sqlite://`, `postgres://`, `mysql://`) with no feature rebuild. SQLite (WAL
mode) is the lightweight default; PostgreSQL/MySQL suit larger deployments.

---

## 4. Workspace structure

```
plombir-git/
├── Cargo.toml                    # workspace root
├── crates/
│   ├── rg-core/                  # core business logic
│   │   └── src/{repo,user,auth,issue,pull_request,wiki,hook,lfs,ci,...}
│   ├── rg-git/                   # Git protocol layer
│   │   └── src/{protocol,transport,object}
│   ├── rg-ssh/                   # SSH server (russh)
│   ├── rg-http/                  # HTTP server + REST API + WebSocket (axum)
│   │   └── src/{api,git_v2,security,ws,oci,...}
│   ├── rg-db/                    # SeaORM entities + ops (re-exports the migrations)
│   ├── rg-db-migration/          # schema history: migrations + migration lock, below rg-db
│   ├── rg-ci/                    # CI/CD engine (native + Gitea Actions)
│   ├── rg-cli/                   # main binary  → plombir-git
│   ├── rg-runner/                # CI runner agent  → plombir-git-runner
│   ├── rg-process/               # bounded child-process lifecycle, CI workspace archives, client transport policy
│   └── rg-mcp/                   # MCP server  → plombir-git-mcp
├── web/                          # SvelteKit frontend
├── plombir-git.example.toml        # sample configuration
├── deploy/                       # deployment assets (Dockerfile, etc.)
└── docs/                         # design and protocol notes
```

> Library crates keep a neutral `rg-*` prefix; the user-facing binaries are
> `plombir-git`, `plombir-git-runner`, and `plombir-git-mcp`.

### Crate dependency direction

```
rg-ci ──> rg-core, rg-db, rg-git, rg-process
rg-cli ──> rg-ci, rg-core, rg-db, rg-git, rg-http, rg-process, rg-runner, rg-ssh
rg-core ──> rg-db, rg-git, rg-process
rg-db ──> rg-db-migration
rg-db-migration ──> none
rg-git ──> rg-process
rg-http ──> rg-core, rg-db, rg-git, rg-mcp
rg-mcp ──> rg-process
rg-process ──> none
rg-runner ──> rg-process
rg-ssh ──> rg-core, rg-db, rg-git
```

The graph lists normal/build Cargo dependencies between workspace crates;
test-only dev-dependencies are intentionally excluded. `rg-runner` and `rg-mcp`
are HTTP clients of APIs served by `rg-http`, but neither has a Cargo dependency
on `rg-http`; the edge runs the other way for `rg-mcp`, whose tools `rg-http`
embeds to serve MCP over HTTP. `rg-mcp` takes `rg-process` only for the start-up
refusal every binary shares (`refuse_retired_environment`). `rg-git` remains protocol-only: its sole internal dependency is
the business-agnostic `rg-process` lifecycle helper. `rg-process::client_policy` holds the loopback predicate and
the same-origin redirect policy that every client carrying a credential shares: the CLI, the MCP server, the
runner, and `rg-core`, which re-exports the redirect policy for its own outbound clients. `rg-ci` and `rg-runner` also pack and unpack every CI
workspace archive through `rg_process::workspace_archive`, so the embedded and
the external runner share one rule for symlinks: a link met while walking a
declared directory is stored as a link, and a declared path that resolves outside
the workspace is refused.

`scripts/architecture-crate-dependency-contract-check.mjs` compares this block
with `cargo metadata`, so adding a crate edge without updating the graph fails
the contract checks. See [CONTRIBUTING.md](CONTRIBUTING.md) for the per-crate
boundary rules.

---

## 5. Data model (core tables)

```
┌─────────────┐     ┌──────────────────┐     ┌──────────────────┐
│   users     │     │   repositories   │     │     issues       │
├─────────────┤     ├──────────────────┤     ├──────────────────┤
│ id          │◄──┐ │ id               │◄──┐ │ id               │
│ username    │   │ │ name             │   │ │ title / body     │
│ email       │   │ │ description      │   │ │ state            │
│ password    │   │ │ owner_id ────────┘   │ │ repo_id ─────────┘
│ is_admin    │   │ │ is_private       │   │ │ author_id        │
│ created_at  │   │ │ default_branch   │   │ │ milestone_id     │
└──────┬──────┘   │ └──────────────────┘   │ └──────────────────┘
       │          │                        │
       │          │ ┌──────────────────┐   │ ┌──────────────────┐
       │          │ │  pull_requests   │   │ │    wiki_pages    │
       │          │ ├──────────────────┤   │ ├──────────────────┤
       │          │ │ id / title / body│   │ │ id / title       │
       │          │ │ state            │   │ │ content (MD)     │
       │          └─│ repo_id          │   └─│ repo_id          │
       │            │ base/head_branch │     │ version          │
       │            │ merged_at        │     └──────────────────┘
       │            └──────────────────┘
       │  ┌──────────────────┐  ┌──────────────────┐  ┌──────────────┐
       │  │  access_tokens   │  │   ci_pipelines   │  │  ssh_keys    │
       │  ├──────────────────┤  ├──────────────────┤  ├──────────────┤
       └─►│ user_id          │  │ repo_id          │  │ user_id      │
          │ token_hash       │  │ config / status  │  │ public_key   │
          │ scopes / expires │  │ trigger          │  │ fingerprint  │
          └──────────────────┘  └────────┬─────────┘  └──────────────┘
                                         │
                                ┌────────┴─────────┐
                                │    ci_jobs       │
                                ├──────────────────┤
                                │ pipeline_id      │
                                │ name / status    │
                                │ log / timestamps │
                                └──────────────────┘
```

Additional tables cover organizations/teams, labels, milestones, comments,
LFS objects, webhooks and deliveries, releases/tags, notifications, package and
container registry metadata, and full-text search indexes. Schema is owned by
`rg-db` (SeaORM entities + migrations, applied automatically on startup).

---

## 6. Core subsystems

### 6.1 Git protocol layer (`rg-git`)

The most protocol-heavy module: it implements the Git Smart Protocol (V1 + V2)
from scratch, so both SSH and HTTP transports share the same core.

**SSH (russh):**

```
git clone/push
    │ SSH
    ▼
russh server (rg-ssh)
  · public-key auth  → looked up in rg-db
  · password auth    → argon2 verification (off-runtime, password limiter)
  · exec_request routes:
      git-upload-pack  → fetch/clone
      git-receive-pack → push
    │
    ▼
rg-git protocol module
  · pkt-line parser         · want/have negotiation
  · capability negotiation  · packfile encode/decode
  · side-band multiplexing
```

**HTTP (axum):**

```
GET  /{owner}/{repo}.git/info/refs?service=git-upload-pack
POST /{owner}/{repo}.git/git-upload-pack
POST /{owner}/{repo}.git/git-receive-pack
GET  /{owner}/{repo}.git/HEAD
```

### 6.2 Pull-request engine

A pull request is a state machine over a **Git diff** plus review and webhook
side effects:

```
OPEN ──► REVIEWING ──► APPROVED ──► MERGED
  │           │
  ▼           ▼
CLOSED    CHANGES_REQUESTED

Merge strategies: merge commit (default) · squash · rebase
```

Diffs are computed against the base and head trees; cross-repository (fork)
PRs are supported by tracking a separate head repository.

### 6.3 CI/CD engine (`rg-ci`)

Pipelines are defined either in the native `.plombir-git-ci.yml` format or in the
Gitea Actions format (`.gitea/workflows/*.yml`). A push to a branch triggers a
pipeline in the background after `receive-pack`; tags and manual triggers are
also supported. The native format's keys, and the rules the engine enforces on
them, are documented in [docs/ci.md](docs/ci.md); the subset of Actions the
second format implements — and everything outside it that is refused — in
[docs/gitea-actions.md](docs/gitea-actions.md).

The two formats are tried in that order, and the fallback from Gitea Actions to
the native file happens only when `.gitea/workflows` is missing or holds no
workflow triggered by this event. A workflow file that exists but is broken —
not UTF-8, invalid YAML, an unsupported `uses:`, a missing local reusable
workflow — fails the trigger with an error naming the file and the reason; it is
never reported as "no CI config found".

```
Pipeline triggered
    │
    ▼
Scheduler (rg-ci)
    ├── Job: test   ─ runner executes ─ status: passed/failed
    ├── Job: build  ─ runner executes ─ artifacts uploaded
    └── Job: deploy ─ runner executes ─ (depends on build)
```

Jobs run on the **embedded runner** by default, or on **external runners**
(`--external-runners`) that authenticate with a runner token and poll for work.
Jobs with an `image` can be executed in Docker (`--docker`). The image must be
an image reference (`rg_process::image_reference`): it is checked when the
pipeline is created and again by both runners. The image is found or pulled
first by a `docker` client that has the operator's allow-listed environment and
none of the job's variables, since only a pull can start a registry credential
helper; `docker create --pull never` then makes a container of the image's ID,
after `--`, with the job's variables (`rg_process::docker_job::prepare`). A job
variable that would reconfigure that client is not passed
(`rg_process::job_environment`). The container's ID is written down before a
third client starts it (`rg_process::container_start`), so a server that takes
over after a crash knows every container it has to stop first. Each stream of a
job's output is kept to a bounded beginning and a bounded end, with the omitted middle marked (`rg_process::CapturedStream`). Job
logs stream to the UI over a WebSocket (`/ws/job/:job_id`); artifacts are stored
and served through the REST API.

### 6.4 Wiki engine

A repository's wiki is a Markdown-backed page store with version history
(edits tracked in the database), rendered server-side and browsable through the
web UI.

### 6.5 MCP server (`rg-mcp`)

`plombir-git-mcp` is a Model Context Protocol server (stdio transport) that
exposes repository data as Tools and Resources to MCP-capable AI agents. It acts
as an HTTP client of the Plombir Git REST API and authenticates with a PAT.

The server serves the same tools over HTTP at `POST /api/v1/mcp`, so an agent
needs no local binary. Each tool call is dispatched in-process through the
server's own router, with the caller's credential and every middleware layer —
which is what lets the server enforce what the CLI cannot:

- **Bot accounts.** An agent gets an account of its own, owned by a person
  (`users.bot_owner_id`). It has no password; its owner mints its tokens
  (`/api/v1/users/bots/...`, the *Agents* settings page) and it stops working
  when its owner does. Its actions carry its own name, shown with its owner's.
- **Token narrowing.** A token can be confined to named repositories, to named
  MCP tools (then it works only through `/api/v1/mcp`), and kept off protected
  branches (merge, push, server-side commit). A request outside that narrowing
  answers `403` and writes `agent.scope_denied` to the audit log. A resource
  read is held to the tool that reads the same thing (`file://` to `read_file`,
  `issue://` to `get_issue`, `repo://` to `list_repos`).
- **A tool reaches only its own routes.** Every tool and resource declares the
  API routes it calls (`rg_mcp::tools::tool_routes`), and the per-route layer
  refuses an in-process call that the router matched to any other route — for
  every caller, narrowed or not. Agent-supplied values are percent-encoded
  into their own path segment and `.` / `..` are refused before that, so a
  repository named `app/pulls/12/ci-approval?` is a repository that does not
  exist, not a different route.
- **Human approval.** Branch protection counts an approval only from a person
  with write access who is neither the pull request's author nor, for a bot's
  pull request, the bot's owner (`branch_protection::service::tally_approvals`);
  bots' approvals never count.
- **Rate limit.** Bot accounts share a per-account budget,
  `[rate_limit].agent_max` per `agent_window_secs`.
- **Audit.** Every tool call writes `agent.mcp_tool_call`, and every audit row
  written while a token is the credential carries `credential.token_id` and,
  through MCP, `credential.mcp_tool`.

---

## 7. Security & operations

- **AuthN/AuthZ** — argon2 password hashing, JWT sessions, Personal Access
  Tokens, MFA and SSO; permission checks map org/team membership to
  `can_read` / `can_write` on Git transport and the REST API. A team's
  `read` / `write` / `admin` permission applies to every repository in its
  organization; teams cannot be assigned to individual repositories.
- **Transport** — optional TLS/HTTPS (rustls); configurable CORS and CSP.
- **Abuse controls** — token-bucket rate limiting with a trusted-proxy list for
  `X-Forwarded-For` / `X-Real-IP`. Argon2 never runs on an async worker:
  `rg_core::auth::password` hashes on the blocking pool behind one
  process-wide limiter (half the cores, a bounded queue and wait, a per-peer
  share for SSH). When it is full, HTTP sheds with `503` and SSH rejects, and
  no lockout strike is counted.
- **Data safety** — parameterized queries, consistent SQLite backup/restore
  commands, health checks (DB ping + filesystem), and an audit log.
- **Observability** — structured `tracing` logs with daily file rotation and a
  request-ID middleware.

---

## 8. Configuration

Configuration is resolved as **CLI args > config file > defaults**. The config
file is TOML (`plombir-git.toml`; see `plombir-git.example.toml` for the operator
template). Model sections include `server`, `database`, `auth`, `ci`, `releases`,
`agents`, `rate_limit`, `smtp`, `tls`, `logging`, `audit`, `retention`, `backup`, `mirror`,
`imports`, `timeouts`, `limits`, `webhooks`, and `observability`. The model and the resolution live in
`rg-cli/src/config.rs` and are shared by **every** subcommand, not just `serve`:
`migrate`, `rebuild-fts`, `backup-db`, `restore-db`, `rotate-instance-key`,
`revoke-instance-key`, `instance-key-status`, `rotate-encryption-key`, `create-admin`, `create-repo`, `import`, `index-repo`,
`list-tombstones`, `reset-mfa`, `set-org-owner`, `disable-maintenance`, `package list` and `package check` all take `--config` and read `[database].url` /
`[server].repo_root` through the same functions the server uses; `import` also
reads `[imports].trusted_origins`, so an operator-only private-origin exception
is identical in server and one-shot import modes. An admin command therefore
cannot silently address a different database or import trust boundary than the
running server.
Correspondingly, **no flag that has a config-file equivalent may carry a clap
`default_value`** — a clap default is indistinguishable from a value the operator
typed, so it makes the config key unreachable; the built-in defaults live in
`config::DEFAULT_*` and are named in each flag's `--help`.
Environment variables use the `PLOMBIR_GIT_*` prefix.

**Path-typed keys are checked at startup, not on first use.** `server.repo_root`,
`tls.cert` / `tls.key`, `logging.file`, `audit.archive_dir` and `backup.dir` are
created and/or write-probed before the servers come up, and a failure aborts the start
with the path, the uid/ownership diagnostic and the knob to fix
(`rg_core::platform::fs::describe_path_error`). `server.host_key` is checked the
same way but only fails the SSH listener — HTTP keeps serving. The rule exists
because the alternative is silent degradation: `audit.archive_dir` used to be
touched only by the hourly archiver loop, so an unwritable directory meant audit
retention never ran and said so in a warning nobody reads.
