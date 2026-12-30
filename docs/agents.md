# Connect your agent

Two minutes from a running instance to an agent that opens issues and pull
requests under its own name: a bot account, a narrowed token, and one config
block for Claude Code, Codex or Cursor.

The MCP server is part of Plombir Git, at `POST /api/v1/mcp`. There is nothing
to install next to it. Every tool call goes through the same access checks as
the REST API, under the bot's credential, and lands in the audit log.

Every step below is run by `scripts/agents-guide-check.sh` against a fresh
trial instance, with the URL and the `Authorization` header read out of the
config blocks on this page.

## 0. An instance

Any Plombir Git instance you are an administrator or a repository owner on. To
try it out, start a throwaway one:

```bash
docker run --rm -p 8080:8080 -p 2222:2222 ghcr.io/nettechnologys/plombir-git:latest plombir-git trial
```

Open the setup link it prints, create your account, and create a repository
(**Dashboard → New Repository**, tick *Initialize repository*). The examples below
use `http://localhost:8080`, your account `you` and the repository `you/app`.
Put your own instance's address wherever `http://localhost:8080` appears.

## 1. A bot account for the agent

**Settings → Agents → Create agent.** Give it a username, for example
`you-agent`. It has no password and cannot sign in; it acts only through the
tokens you mint for it, and it stops working when your account does.

## 2. Access to the repository

**Repository → Settings → Collaborators → Add collaborator**: `you-agent` with **write**
access. That is the bot's access, the same as a person's. Nothing else gives it
any.

## 3. A token, narrowed

Back in **Settings → Agents**, open the bot's **Tokens** and create a **New
token**:

- **Repositories:** `you/app`. The token reaches nothing else, even where the
  bot account could.
- **MCP tools:** leave empty for now, or list the tools you allow (for example
  `read_file, create_issue, create_pr, list_review_comments`). A token with a
  tool list works only through `/api/v1/mcp`.
- **Keep off protected branches:** leave it on. The bot then cannot merge,
  push or commit to a protected branch; a person does that.

Copy the token. It is shown once. Put it in your shell's environment, where
all three clients below read it from:

```bash
export PLOMBIR_AGENT_TOKEN='paste-the-token-here'
```

<details>
<summary>The same three steps over the API</summary>

Creating a credential needs a recent login (*sudo mode*): a session token from
the last ten minutes, or the one `POST /api/v1/users/me/sudo` returns after
confirming your password.

```bash
BASE_URL=http://localhost:8080
curl -fsS -X POST "$BASE_URL/api/v1/users/bots" \
  -H "Authorization: Bearer $YOUR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"username": "you-agent"}'
curl -fsS -X POST "$BASE_URL/api/v1/repos/you/app/collaborators" \
  -H "Authorization: Bearer $YOUR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"username": "you-agent", "permission": "write"}'
curl -fsS -X POST "$BASE_URL/api/v1/users/bots/you-agent/tokens" \
  -H "Authorization: Bearer $YOUR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name": "agent", "repositories": ["you/app"], "deny_protected_merge": true}' \
  | jq -r '.token'
```

</details>

## 4. The client

The server speaks MCP's Streamable HTTP transport: one JSON-RPC message per
`POST`, the token as `Authorization: Bearer <token>`.

### Claude Code

```bash
claude mcp add --transport http --scope user plombir-git http://localhost:8080/api/v1/mcp --header "Authorization: Bearer $PLOMBIR_AGENT_TOKEN"
```

The shell puts the token's value into `~/.claude.json`. To keep it out of
files, put the server in the project's `.mcp.json` instead, where Claude Code
reads `${PLOMBIR_AGENT_TOKEN}` from the environment when it starts:

```json
{
  "mcpServers": {
    "plombir-git": {
      "type": "http",
      "url": "http://localhost:8080/api/v1/mcp",
      "headers": {
        "Authorization": "Bearer ${PLOMBIR_AGENT_TOKEN}"
      }
    }
  }
}
```

`claude mcp list` shows whether it connected.

### Codex

In `~/.codex/config.toml` (or a trusted project's `.codex/config.toml`):

```toml
[mcp_servers.plombir-git]
url = "http://localhost:8080/api/v1/mcp"
bearer_token_env_var = "PLOMBIR_AGENT_TOKEN"
```

Codex sends the variable's value as `Authorization: Bearer …`. Start `codex`
from the shell where `PLOMBIR_AGENT_TOKEN` is set.

### Cursor

In `~/.cursor/mcp.json`, or `.cursor/mcp.json` in a project:

```json
{
  "mcpServers": {
    "plombir-git": {
      "url": "http://localhost:8080/api/v1/mcp",
      "headers": {
        "Authorization": "Bearer ${env:PLOMBIR_AGENT_TOKEN}"
      }
    }
  }
}
```

Cursor reads `${env:…}` from the environment it was started in.

### Other clients

Anything that reads an `mcpServers` block with a remote server takes the same
URL and header. For a client that only starts local processes, run the stdio
binary `plombir-git-mcp` instead — see the [MCP reference](mcp.md#mcp-server-plombir-git-mcp).

## 5. A first task

Ask the agent, for example:

> Read issue #1 in `you/app` on Plombir Git, make the change it asks for on a
> new branch, and open a pull request. Then wait for my review and apply what
> I suggest.

Or start smaller: *"List the files in `you/app` and open an issue describing
what the README is missing."*

What you will see:

- The issue and the pull request are the bot's, marked as a bot, with you named
  as the person it works for.
- Every tool call is in the administrator's **Audit Log** as `agent.mcp_tool_call`, with
  the repository in the *Resource* column and the issue or pull request number
  and file path in its details. Long names are cut, and the row is written even
  if the agent disconnects before the answer. A request the token's narrowing
  refused is there too, as `agent.scope_denied`.
- The bot's approval does not count toward a protected branch's required
  approvals, nor does that of its owner or of whoever [started the
  run](branch-protection.md#whose-approval-counts), and its token cannot merge there. You review and press *Merge*.
  Working alone with your own bot: [one person and their
  agent](mcp.md#one-person-and-their-agent).

## When it does not connect

| Symptom | Cause |
|---------|-------|
| `401` | No token, a wrong one, or a revoked one. Check that the client's process sees `PLOMBIR_AGENT_TOKEN`. |
| `403`, *this token may not use the tool '…'* | The token has a tool list without that tool. Mint a new token with it. |
| `403` on a repository | The token's repository list leaves it out, or the bot is not a collaborator there. |
| The agent's merge is refused | The branch is protected and the token is kept off protected branches. That is the point: a person merges. |
| `http://` refused by the client | Some clients want HTTPS for a remote host. Put the instance behind TLS ([deploy guide](../deploy/README.md)); `localhost` is fine without. |

## Assign an issue to your agent

![An issue assigned to a bot: its run, live log, pull request, a review round and a person's merge](screenshots/agent-issue-demo.webp)

Everything above runs the agent on your machine. You can also hand it an
issue and walk away: the server starts the agent in a container on a runner
of this instance, under the bot's name, and a few minutes later there is a
pull request for you to review. The agent reads its task from the server,
works through the same MCP endpoint, and pushes only to its own branch.

### What the instance needs

An administrator switches this on, because the agent reads text other people
wrote (see [what it can and cannot do](#what-the-agent-can-and-cannot-do)):

```toml
[server]
external_url = "https://git.example.com"   # the address the container reaches the server at

[ci]
docker = true                              # or an external runner that runs Docker jobs

[agents]
enabled = true
```

Switching it off again takes a restart, and the restart stops every run: one
that was waiting is not queued, the job of one at work is cancelled, and the bot
says on the issue that agent runs are switched off on this server. No runner is
handed an agent's job after that, nor the model key, and the tokens of runs open
nothing from the first request on. A bot's own access tokens are ordinary ones
and stay as they are.

A run only ever starts in a Docker container, behind its egress proxy. An
instance with neither Docker for CI nor an external runner refuses, and the bot
says so on the issue. The runner pulls the proxy image,
`ghcr.io/nettechnologys/plombir-git` at the server's version, the first time;
an external runner must be of this version or newer to be handed a run.

The Docker daemon has to be Engine 25.0.5 or newer (26.0.0 on its line, 23.0.11
on the 23 line). An older one forwards the DNS queries of a container on an
internal network to the host's resolver from the host's own network when that
resolver is a loopback address, as on a stock Ubuntu host (CVE-2024-29018), so
a name like `<data>.attacker.example` would leave the host past the proxy. A
run on such a daemon fails before the agent starts, and its log names the
version it found.

When the agent's job ends, its token stops working at once. If the server cannot
read what the job did, such as its branch, it tries again every minute. If that
fails for 15 minutes, counted from the first try and not from the end of the job,
the run ends as failed and says so, the bot is free for the next one, and the
server's log has the error.

### Give the bot a profile

**Settings → Agents**, then *Automatic agent runs* under the bot. Or with the
API, from a fresh login session (setting a model key needs one):

```bash
curl -X PUT http://localhost:8080/api/v1/users/bots/you-agent/agent \
  -H "Authorization: Bearer $YOUR_SESSION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"enabled": true, "preset": "claude_code", "model_key": "'"$ANTHROPIC_API_KEY"'",
       "repositories": ["you/app"]}'
```

| Preset | What runs | Checked against |
|--------|-----------|-----------------|
| `claude_code` | `claude -p --bare --dangerously-skip-permissions --mcp-config … --strict-mcp-config` in `node:22-bookworm`; the key goes in as `ANTHROPIC_API_KEY` | Claude Code 2.1.332 |
| `codex` | `codex exec --dangerously-bypass-approvals-and-sandbox -C <clone>` with the MCP endpoint and `PLOMBIR_AGENT_TOKEN`; the key goes in as `CODEX_API_KEY` and `OPENAI_API_KEY` | codex-cli 0.172.0 |
| `custom` | your `image` and `command` | — |

`--bare` and `--strict-mcp-config` matter: without them Claude Code would run
the hooks and MCP servers a repository's `.claude/` and `.mcp.json` name. The
Codex preset leaves repository hooks untrusted. The model key is the bot
owner's: it is stored sealed, never shown again, and masked in the run's log.
The run's token is masked there too, also inside `<bot>:<token>` in base64.
git in the job gets the token from a credential helper that answers for this
server only, so the token is not sent to any other host the agent fetches from.

`repositories` is your consent. A repository admin can add anybody's bot as a
collaborator; a run starts only in a repository you listed, so nobody else
spends your key. The bot also has to be a collaborator with write access
there ([step 2](#2-access-to-the-repository)).

### Assign the issue

On the issue page pick the bot under *Assignee* and press *Save*, or:

```bash
curl -X PATCH http://localhost:8080/api/v1/repos/you/app/issues/1 \
  -H "Authorization: Bearer $YOUR_SESSION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"assignee": "you-agent"}'
```

Only a person with write access starts a run, never a bot. The agent works from
the issue as that request saves it: when you rewrite the issue and assign the
bot in one save, it gets the new text. On the issue you then see:

- the bot's comment *"I'm on it"* with a link to its live log;
- the *Agent runs* panel: queued, running, then done with *Pull request #N*,
  or failed with the reason;
- the bot's comment *"I opened #N for this"*, or *"I could not finish this"*
  with the end of its log, or [its question](#when-the-agent-has-a-question).

The pull request is the bot's, on a branch under `agent/you-agent/`. Its CI
does not run until a person with write access approves its current head
(*Approve and run* on the pull request), and every new push asks again. The
approval starts the workflows with `on: pull_request` and those with `on: push`,
so a required check of either kind gets its answer. The `on: push` ones start once
for a commit, however many people approve it. If the server stops between the
approval and the start, approve the head once more: *Reapprove CI for this
commit* on the page, or
`POST /api/v1/repos/{owner}/{name}/pulls/{number}/ci-approval` with
`{"head_sha": "<the commit you looked at>"}`. The page approves the head it
showed you:
when the bot pushed after you loaded it, the approval is refused and the page asks
you to look again. A person merges it; the bot's approval never counts.

A push to a branch under `agent/you-agent/` starts no `push` pipeline, also
when a person pushes it: a one-line fix on top of the agent's commits vouches
for that line, not for the workflow files the agent left on the branch. The
pipeline of that push starts with the approval above, on the approved head.

The approval has to stand whenever that branch is built again. A retry, a run
started by hand, a manual job and the approval of a deployment answer `409` when
nobody approved the commit, when whoever did can no longer write to the
repository, and when the branch has no pull request to approve it on.

The run's own pipeline is not CI of the commit it started from. A protected
branch that requires status checks does not look at it: a run that succeeded
opens no merge the commit's CI holds, one that failed or was cancelled shuts
none, and a commit only an agent ran on counts as having no CI. A finished run
starts no auto-merge either.

### When the agent has a question

An agent that cannot go on without a person calls the MCP tool `ask_question` and ends
its run. The bot then posts the question on the issue, addressed to whoever started the
run, and the run is `asked`: neither done nor failed. The tool exists only for a run on
an issue. An ordinary comment of the agent's is no question and no result: a run that
leaves nothing but comments, so no pull request, no question and no
[issues it created](#letting-an-agent-create-issues), has failed.

Answer in a comment on the issue that mentions the bot, for example *"@you-agent keep
the old format"*. That starts its next run, from a fresh checkout of the default branch.
Its task holds the issue, the question and your answer.

> A comment that mentions the bot after a question starts a run, and that run spends the
> bot owner's model key. Everybody with write access to the repository can start one so,
> just as they can by taking the bot off the issue and assigning it again. The same
> checks and the same limit of runs a day hold for both.

- Names in the text of a question notify nobody. The person it is addressed to is told,
  and so are those who follow the issue, as of any comment. The bot's model key is masked
  in a question, as it is in the job's log.
- Without an open question a mention on the issue starts nothing, and the bot says
  nothing. Neither does the mention of somebody without write access, or of a bot.
- The question must already be waiting when the comment is written. A mention while
  the bot is at work starts nothing. Of two answers to the same question only one
  starts a run. If that run stops, write a new comment to try again.
- A refused answer, for example over the day's limit, leaves the question open.
- If the server cannot check the question, it saves your comment without
  starting a run. Mention the bot in a new comment to try again.
- When the run an answer started fails, is cancelled or takes too long, the question can
  be answered again unless the run already opened a pull request.
- A question that somebody edits or deletes takes no answer any more, and the bot says so
  when it is mentioned. Closing the issue or giving it to somebody else ends the wait too.
  Assigning the bot again starts it from the beginning, without the earlier questions.
- An issue closed during the run gets no question: the run ends as failed and says why.
- A round of review on a pull request of the same issue leaves its question as it is.
- The next run reads at most 8192 characters of a question and 12288 of an answer. Where
  its task cuts them short, it says so.
- Answers on one issue share a count across all bots, including runs that failed.
  A new assignment keeps that count. The next bot compares it with its own limit
  (5 by default). Review rounds on pull requests count separately.
- For assignments, answers and review rounds the server checks access and limits
  again when it records the run. When either runner takes the job, the profile
  must still allow the repository, the bot and its owner must be active, and
  both the bot and the person who started the run must still have write access.

The question is text of an agent that has read the issue, so the next run gets it with a
note that it is to be read and not obeyed. Read it that way yourself.

`GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs` shows such a run with
`"status": "asked"` and `"question": {"comment_id": 12, "url": "…", "waiting": true}`.
`waiting` says whether the question still takes an answer. It turns `false` once an answer
has started a run, the question was edited or deleted, or the issue was closed or given to
somebody else. The limits above may refuse an answer while it is `true`.
`url` is `null` on a server without an `external_url`. A client that waits for a run to
end should look at `active` and not at a list of statuses: there may be new ones.

### Letting an agent create issues

By default an agent run cannot create issues. The bot's owner can switch on
`can_create_issues` in its agent profile (in **Settings → Agents** or via
`PUT /api/v1/users/bots/{bot}/agent`) and set `max_issues_per_run` (default 10,
up to 50).

- The MCP tool `create_issue` is advertised and accepted only while the live
  profile has `can_create_issues` on; turning it off takes effect on the next
  call without waiting for the run to end. The tool is the agent's only way: the
  run's token works through MCP and git, so a direct
  `POST /api/v1/repos/{owner}/{name}/issues` with it is refused with `403`
  whatever the setting is.
- An agent run creates issues only in its own repository, using existing labels
  and an existing milestone. An unknown label or milestone is refused and leaves
  nothing behind.
- The per-run ceiling is counted and enforced inside the issue creation
  transaction under the run's lock, so concurrent calls cannot exceed it, and a
  run that has ended or been cancelled cannot create any further issues.
- An agent run cannot set an assignee, and creating an issue starts no agent run,
  whoever its text mentions. Afterwards it is an issue like any other: when somebody
  with write access assigns an agent to it, that agent's run starts. The agent
  splits the work, and a person hands it out.
- Title and body pass through the same secret masking as every other text
  published by a run. Mentions in the text follow the same notification rules as
  a bot's issue comment.
- A run that creates at least one issue and finishes without error succeeds even
  without opening a pull request. A run with no pull request, no question and no
  created issues still counts as failed.
- A question comes before the created issues. A run that created issues and also
  called `ask_question` ends as `asked`, or as failed if its own issue was closed
  before the question could be posted. The issues it created stay in both cases.
- The *Agent runs* panel and
  `GET /api/v1/repos/{owner}/{name}/issues/{number}/agent-runs`
  (`created_issues`) link every issue the run created.

### Review rounds

Mention the bot in a review or a line comment on its pull request —
*"@you-agent the test is missing"* — and it starts the next round on the same
branch. Its task holds the review comments it has not worked on yet, with file
and line, by people with write access. It pushes to that branch and opens no
new pull request.

Nothing starts when the mention is by someone without write access, by a bot
(no bot → bot loops), in a closed or merged pull request, or in a pull request
the bot did not open. A mention while it is already working on the pull
request waits for the next round, and the bot says so.

### Cancel a run

*Cancel run* on the issue's panel, on **Settings → Agents → Runs**, or:

```bash
curl -X POST http://localhost:8080/api/v1/repos/you/app/agent-runs/7/cancel \
  -H "Authorization: Bearer $YOUR_SESSION_TOKEN"
```

The person who started the run, the bot's owner and a repository admin may
cancel it; a writer who is none of those may not. The bot's owner can also stop
a run in a repository they cannot read, by the bot's name —
`POST /api/v1/users/bots/{bot}/agent-runs/{id}/cancel`, which is what the *Runs*
page sends. Cancelling the run's pipeline on the CI page does the same.

Taking the issue off the bot, or giving it to somebody else, stops the run too,
so while the bot is at work the same people may do it and anybody else is
refused with `403`. The rest of the issue stays open to every writer, and so is
the assignee once the run has ended.

A run also stops by itself when what let it start is gone: agents are switched
off for the whole instance and the server restarted, the bot's profile is
switched off or no longer lists the repository, the account of the bot's owner
is deactivated, or the bot or the person who started the run can no longer write
to the repository. Removing either of them, lowering what they may do, or
deactivating or deleting any of these accounts ends the run right away; whatever
else takes the access away does within a minute. When the run cannot be ended
together with the change, the answer is `202` with `agent_runs_stopping: true`:
the access is gone, and the run ends within a minute. The bot says which on the
issue. A run cancelled before it reached the queue gets no pipeline.

### Limits

| | Default | Where |
|--|---------|-------|
| Longest run | 30 minutes, up to 4 hours | profile; `[agents] max_timeout_secs` caps every profile |
| Runs per bot a day (UTC) | 20 | profile; `[agents] max_runs_per_day` |
| Runs of one bot at a time in a repository | 1 | — |
| Review rounds on one pull request | 5 | profile |
| Runs that answers start on one issue | as many as review rounds, counted apart | profile |
| Issues created per run (when `can_create_issues` is on) | 10, up to 50 | profile |
| Waiting for a runner to take the job | 30 minutes | — |

Going over a limit is a comment from the bot that says which one, not
silence.

### What the agent can and cannot do

The run's token belongs to the bot, works only through MCP and git, is limited
to this one repository and to the branch the run may write, and is deleted when
the run ends. It cannot merge, approve, edit or label issues, retry or cancel
pipelines, or push anywhere but its own branch, and it creates issues only when
the bot's profile explicitly enables `can_create_issues` (without assigning
anyone and up to the profile's per-run limit). So an instruction hidden in an
issue cannot merge into `main` or rewrite a workflow to reach the repository's
secrets: the run gets none of them, no `CI_JOB_TOKEN` and no
`CI_OIDC_TOKEN_URL`, and CI on what it pushed waits for a person. Nor can it
move or delete the branch of an open pull request that is not its run's own, so
a later run cannot rewrite one an earlier run opened. The task holds only the
issue, text by people with write access and the questions of the bot they answered, with invisible characters, HTML
comments and what the rendered page hides taken out — a link definition (a link
that uses one is written out inline), a `<template>`, the attributes of raw
HTML other than a link's or an image's; a link's URL and title and an image's
alt text stay, as you see them on hover; the issue page warns you when the
issue's author cannot write. The MCP tools hold the agent to the same rule: it
reads the title and body of its own issue and pull request, and of issues and
pull requests written by people with write access; anybody else's — a reader's,
a fork author's, an imported one — comes back as a note that it is hidden. The
comments, reviews and line comments it lists are only those of people with
write access, and the questions its own run goes on from. Global search is not among its tools; it searches this
repository's code instead.

CI is read by the same rule. A pull request's pipeline runs the workflow files
at its head, so the agent reads the run name, the stages, jobs, scripts and
steps, and the commit it ran on only for its own pull request, one by a person
with write access, and a pipeline that is no pull request's — a push, a manual
or scheduled run, a merge group a person queued. A fork author's pipeline shows
only its status, with a note that the rest is hidden, and the branch name of a
fork author's pull request is hidden the same way. Job logs are not among its
tools. Code is read as code: the agent reads every branch of this repository,
its own pull request's diff and those of same-repository pull requests, as a
clone would. A fork's head lies in another repository, which its token does not
reach, so a fork pull request's diff is refused to it. The fork's commits
copied into this repository to diff or merge them are refused by SHA too: the
file tools, `read_file` among them, read a commit only when this repository's
branches or tags reach it, as a clone does.

**The agent's container reaches only an allowlist.** It runs alone on an
internal Docker network with no route out, no IPv6 and no address of the host
on it; external names do not resolve in it. Its one way out is an egress proxy
in a sidecar container, which connects only to:

- this instance, at its `external_url`;
- the model API of the preset (`api.anthropic.com` for Claude Code,
  `api.openai.com` for Codex);
- the package registries: npm, PyPI, crates.io and the Go module proxy;
- the hosts you add to the profile under *Network*, one per line: `host`,
  `host:port` or `*.domain`. A custom profile adds its model API here.

The proxy resolves names itself and refuses an address unless that address is
itself on the list, so an entry in the container's `/etc/hosts`, a direct
connection without the proxy variables, or an IPv6 address gets nowhere. A
request also carries the name it was let through for, since one address of a
CDN serves many sites: the proxy sets the `Host` of a plain `http://` request,
and a tunnel's TLS handshake must ask for that name in the clear (SNI, without
Encrypted Client Hello). A tunnel to port 443 or 80 carries TLS only; an entry
that names its own port, `host:port`, also carries other protocols. The
isolation holds for everything in the container — the agent, its MCP client,
git, a hook. If the proxy cannot start, the run fails before the agent starts;
if it stops mid-run, the run fails and says so. It never runs on an open
network instead. The proxy runs from this instance's own image at the server's
version (`[agents] egress_proxy_image` names a mirror), and an external runner
older than this version is not handed agent runs.

What the list does not stop: the allowed hosts are still channels. The model
API takes whatever the agent sends it and a registry takes a package. Assign
issues whose text you have read and keep the model key's spending limit low.
