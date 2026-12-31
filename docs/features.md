# Features and stack

[← README](../README.md)

## Features

| Area | Capability | Implementation |
|------|------------|----------------|
| Git transport | Smart Protocol V1 & V2 over HTTPS and SSH (`russh`); pkt-line, sideband-64k, packfile encode/decode | [V2 transport](../crates/rg-git/src/protocol/v2.rs) |
| Repositories | Create / delete / transfer, fork, private & public, collaborators (read/write/admin), file & tree browsing, file editing in the browser (UTF-8 text; a file in another encoding is shown but cannot be saved from there; a new branch for an edit starts from the branch, tag or commit the file was opened at, and is made only once the author confirms it), commit log, branches, tags, pull and push mirrors | [Repository API](../crates/rg-http/src/api/repos.rs) |
| Auth | User registration & login (argon2 + JWT), SSH public-key auth, Personal Access Tokens, MFA, SSO, remembered browser sessions | [Auth API](../crates/rg-http/src/api/auth.rs) |
| Issues | Create, view, edit and delete issues and comments; reactions to the comments of issues and pull requests ([API](api.md#reactions)); close/reopen, by hand or by the merge of a pull request that says `Closes #12` ([details](#issues-a-merge-closes)), labels, milestones, Gitea-compatible issue templates and chooser ([template reference](issue-templates.md)) | [Issue API](../crates/rg-http/src/api/issues.rs) |
| Pull requests | Diff, three merge strategies (merge / squash / rebase), cross-repo (fork) PRs, code review (approve / request changes / inline comments), branch protection ([reference](branch-protection.md)), repository pull-request template ([reference](issue-templates.md#pull-request-templates)), CODEOWNERS auto-review ([reference](codeowners.md)) | [PR API](../crates/rg-http/src/api/pulls.rs) |
| Wiki | Markdown page CRUD with revision history stored in the database (no `.wiki.git` repository) | [Wiki API](../crates/rg-http/src/api/wiki.rs) |
| Git LFS | Batch API, object upload/download, zstd compression; works from both the HTTPS and the SSH clone URL ([details](using-git.md#git-lfs)) | [LFS API](../crates/rg-http/src/api/lfs.rs) |
| CI/CD | Native `.plombir-git-ci.yml` pipelines ([schema reference](ci.md)) and Gitea Actions (`.forgejo/workflows/*.yml`, `.gitea/workflows/*.yml` or `.github/workflows/*.yml`, the first the commit has, [supported subset](gitea-actions.md)); embedded or external runners, optional Docker execution, artifacts, live job logs over WebSocket | [CI API](../crates/rg-http/src/api/ci.rs) |
| Webhooks | Registration, delivery, HMAC-SHA256 signatures, delivery history | [Webhook API](../crates/rg-http/src/api/webhooks.rs) |
| Notifications | In-app, per-event email (SMTP) and Telegram, security alerts, and real-time WebSocket delivery | [Notification delivery](../crates/rg-core/src/notification/thread.rs) |
| Registries | Package registry and OCI container registry; a package name is one package by the rule of its protocol — NuGet ids and crates whatever their case, PyPI projects whatever their case and separators — and two spellings from before that rule are both kept, listed apart and offered to clients together. The stock clients publish and install: `mvn deploy` and `gradle publish` with module metadata, signatures, SBOMs and snapshots, `dotnet nuget push` with an API key, `gem push`, `install` and `yank`, `npm publish`, `deprecate` and `unpublish`, `twine upload`; Composer packages need no version in `composer.json` | [Package API](../crates/rg-http/src/api/packages/mod.rs) |
| Search | Global search of repositories, issues, wiki, PRs, users and indexed code; repository code search in the browser and AI API (build a code index explicitly before the first search; a file over 1 MiB is left out, and on PostgreSQL also one with more different words than a `tsvector` holds; the AI API searches the default branch and refuses any other `ref`) | [Search API](../crates/rg-http/src/api/search.rs) |
| Import | Pull repositories, issues, PRs, labels, milestones, release records and wiki from GitHub / GitLab / Gitea / Forgejo; issues and PRs keep their source numbers; an import whose source refuses requests for a while waits for it, on LFS objects as on everything else, an hour or so at a time and twelve hours altogether, and its stage says until when; one the source cut off for longer says when to start it again, and started again into the same repository goes on where it stopped: each issue, PR and release is recorded with the server and repository it came from, so another source's object of the same number is a conflict and not "already here"; an issue or PR is written with everything on it or not at all, and one that was refused is named and tried again by the next import; issues and PRs are saved page by page as the source lists them, and an answer over 64 MiB, a list over 10 000 pages or more records than `[imports].max_clone_size_mb` end the import with that reason, what arrived being kept; imports into one repository take turns; every PR head commit is kept even when its branch is gone, and an import that finds the repository cloned already fetches the heads of PRs opened or pushed to since, and every LFS object that is missing here if this source is where the repository was cloned from, without moving a branch that is here; an open PR from a fork is opened here from a branch of its own, `pr-<number>/<branch>`, never from this repository's branch of the same name, and CI of that branch waits for a writer to approve the exact commit, as a fork's does; one whose commit the source did not give is closed here and named in the receipt; a feature the source repository has turned off is named there too; a title, label or milestone longer than 255 characters is shortened, the whole title opening the text below it, and named in the task's stats, while a label or milestone that would then have the name of another one is left out; a PR's comments on lines of the diff come over under the review they were written in, on the line, side and commit the source placed them; who an issue or PR was assigned to, and whose review it asked for, is kept as the source's logins beside it; a GitHub, Gitea or Forgejo release brings its files, each stored under the SHA-256 of what arrived (checked against the one GitHub lists) and paid for out of the repository's `[limits]` and the import's clone budget, and a file that could not be brought is named in the task's stats with the reason — a GitLab release's links are not fetched; imported release authorship belongs to the importing account; the repository an import creates is private unless the request says otherwise; a finished import answers a `receipt` (`GET /api/v1/imports/{id}`) that sets the source's listing beside what the repository holds — branches and tags by SHA, the default branch by its head commit, issues, PRs, labels, milestones, releases, comments, reviews and LFS objects — names what is missing, and lists what no import can bring (secret values, branch protection, webhooks, reactions) | [Import service](../crates/rg-core/src/import/service.rs) |
| Operations | TLS/HTTPS, TOML config, rate limiting, log rotation, unified pagination, registered GPG/SSH commit-signature verification, audit log, health checks | [Server startup](../crates/rg-cli/src/serve.rs) |
| AI agents | Model Context Protocol built into the server (`POST /api/v1/mcp`) and as a stdio binary (`plombir-git-mcp`); bot accounts, narrowed tokens, per-bot rate limits and audit ([details](mcp.md#mcp-over-http-and-agent-accounts)) | [MCP API](../crates/rg-http/src/api/mcp.rs) |
| Releases | Release assets with optional in-toto / DSSE attestations signed by the instance key | [Release API](../crates/rg-http/src/api/releases.rs) |
| Web UI | SvelteKit (Svelte 5) SPA (login, repos, issues, PRs, wiki, CI, review, orgs, notifications, search and file blame), English, Chinese and Russian i18n | [App layout](../web/src/routes/+layout.svelte) |

Databases: SQLite, PostgreSQL, and MySQL are all supported and selected at
runtime from the scheme of `--db-url` / `[database].url` — no feature rebuild
required. MySQL has to be 8.0 or newer: branch, tag, file and package names are
told apart by case, which takes a collation older servers do not have. MariaDB
is used through the same scheme and has to be 10.10.1 or newer; on one that ran
version 0.4.6 or older, [look for limits it lost](cli.md#limits-mariadb-lost).

Commit signatures are checked against public keys registered at **Settings →
Commit Signing Keys** (or `GET/POST/DELETE /api/v1/users/signing-keys`). GPG
and SSH signing keys are separate from SSH login keys. Registering one requires
a login session and a verified account email; the commit's committer email must
match that account email. Unknown keys receive an undeterminable signature
status and cannot satisfy a branch's **Require signed commits** rule. The Docker
image includes GnuPG and checks signatures with a temporary, instance-owned
keyring and SSH allowed-signers file; the host account's keyring is never a
source of trust. Configure email confirmation before enabling the rule on a
fresh instance, then register at least one signing key.

## Approving and merging what you have seen

A push can land between opening a pull request and pressing a button on it. So
whoever approves or merges can say which commit they looked at, by its full id:

| Request | Field | Without it |
|---------|-------|------------|
| `POST …/pulls/{number}/merge` | `head_sha` (or `sha`, as on GitHub) | the current head |
| `PUT …/pulls/{number}/auto-merge`, `PUT …/pulls/{number}/merge-queue` | `head_sha` | the current head |
| `POST …/pulls/{number}/reviews` with `"action": "approve"` | `commit_id` | the current head |
| `POST …/pulls/{number}/ci-approval` | `head_sha` | HTTP 400 |
| `POST …/pulls/{number}/comments` with a `suggestion` | `commit_id` | a remark that cannot be applied |

It is the `head_sha` of the pull request or of its diff (`GET
…/pulls/{number}/diff`). If the head is another commit by now, an approval or a
merge returns HTTP 409 with `error.reason` set to `head_moved`, and nothing is
approved, merged or queued. The web page always sends the commit it showed, and
offers to load the new changes when it is refused.

A client that leaves the field out, as clients of GitHub and Gitea may, approves
or merges the head there is when the request arrives, whether or not anybody has
seen it. Approving the CI of a head hands it the secrets of the repository, so
that request has to name the commit.

The web page sends the commit of the changes it shows. If they could not be loaded,
it does not offer to approve or merge until they are.

A suggestion replaces lines by their number in the file of its `commit_id`. Once
the head is another commit it is refused with HTTP 409 when applied, and the file
stays as it is. Without `commit_id` the server cannot tell which lines were meant:
the proposed text is quoted in the comment, whose `suggestion` is `null`.

A comment says in `commit_named` whether its author named the commit. It is
`false` for every comment written before this version: earlier servers filled in
the current head, which may not be the commit the lines were counted in. The
suggestions among them can still be read, but applying one returns HTTP 409; make
the suggestion again on the current changes.

## Large changes

A pull request, a comparison and a commit are answered with only so much of their
changes, whoever asks:

| Limit | |
|-------|---|
| Files listed | 1000, the first ones by path |
| Entries of the two trees that are compared | 200 000 that differ, directories included; 32 MiB of paths; 30 seconds |
| Patch of one file | 256 KiB |
| All patches together | 2 MiB |
| File that is read | 8 MiB, and 128 MiB of all files together |
| The changes as JSON | 8 MiB |

What is past them is left out and said to be:

| Field | |
|-------|---|
| `truncated` | something was left out |
| `truncation_reason` | `too_many_files`, `diff_too_large` or `file_too_large`: the first of them that applies |
| `files_complete` | whether every changed file is listed; `stats.files_changed` counts them all |
| `stats.at_least` | the comparison itself ended at its limit: there are more changed files than `stats.files_changed`, the listed ones are not the first, and none has a patch |
| `stats.attributes_ignored` | the `.gitattributes` for the changed files take more than 4 MiB, or are looked for in more than 100,000 directories: the line counts are made without them and include files marked as binary |
| `files_changed[].patch_omitted` | why this file has `patch: null` and no `lines`: `file_too_large`, or `diff_too_large` when the files before it had filled the answer |

A patch is there in full or not at all. A file that was not read has `0` for
`additions` and `deletions`, and the totals do not count it. `base_sha` and
`head_sha`, `parent_sha` and `sha` for a commit, name the two commits: `git diff`
between them in a clone shows the rest. CODEOWNERS and the merge itself go by all
files, not by the listed ones. With `stats.at_least`, CODEOWNERS asks every owner
it names, and a workflow with a `paths` or `paths-ignore` filter runs. A comparison also lists at most 250 commits, fewer
if their messages take more than 1 MiB, and cuts a message at 64 KiB.

The merge has limits of its own, because a few objects can name millions of
files. If the pull request and its base branch together change more than 500,000
files and directories since their merge base, or both change more than 100,000 of
the same ones, a merge, squash or rebase is refused with `409` before it begins,
and an entry of the merge queue fails with the same reason and is not tried
again. So it is when the `.gitattributes` beside the changed files are more than
4 MiB together: a merge that ignored them could be wrong. Merge the two in a clone
and push the result. A rebase is held to the same limits for each of its commits
as well, and to two minutes for all of them.

Every way to merge goes by the `.gitattributes` of the branch it merges into, as a
clone does. The merge queue needs git 2.41 or newer on the server for that.

## Merge queue

The queue builds a speculative merge against the current base branch and waits
for its CI before merging. That CI is of the event `merge_group`. If no CI file names
it, nothing checks the merge itself, and the pull request in the queue says so. A pull request from a fork requires explicit CI approval of its current
head by an active human maintainer with write access to the base repository,
even if no CI is configured. Enqueueing by a human or bot does not grant that
approval. A changed head or an approver who no longer meets those requirements
fails the entry and cancels its previous pipeline. After approving the current
head, enqueue the pull request again.

A pull request that cannot be merged does not hold up the ones behind it. Its
entry fails, with the reason in the timeline, if there is no base branch, no head
commit, no history in common with the base branch, or if the fork does not have
the head commit any more. A missing branch or commit is noticed before any
approval or check is waited for. After any other error the entry keeps its place, the next
one is taken, and the failed one is tried again with every pass. Without any other
occasion there is a pass about every ten minutes. If the entry does nothing but
fail for an hour, it is given up. A push to the pull request or a new enqueue
starts the hour anew. A database error stops the
pass and counts against no entry. A request to enqueue answers for its own pull
request, not for one that broke beside it.

A merge group has failed once a job has that may not fail. If a job of it waits
for an approval or for somebody to start it by then, it is no longer waited for:
once nothing else of the pipeline is at work, the pipeline is canceled and the
queue goes on with the next entry. Nobody can approve or start a job in the
pipeline of a merge group that has failed or that has left the queue; the API
answers `409`. If the pipeline cannot be canceled, the entry stays until the
next pass.

A canceled pipeline fails the entry as well, and the queue goes on at once. It does
not matter whether a person canceled it or a newer pipeline of the same
`concurrency` group. A group name with `${{ github.ref }}` in it is each merge
group's own.

So does a pipeline [every job of which was skipped](ci.md#when-every-job-is-skipped):
it has not checked the merge. Let a job run for the `merge_group` event, then
enqueue the pull request again.

If somebody else changes the base branch while the queue is merging, the entry
goes back to its place and is built again on the new tip.

If the server stops while it merges, the next pass sees what became of the pull
request. If it was merged, the entry is finished and the queue goes on; if not, the
entry goes back to its place and is merged again. An entry that this happens to
twice fails, with the reason in the timeline. A merge that another server is still
making is left to it, however long it takes. Where the repositories are on a file
system without file locks nobody can tell, and the entry is left alone for half an
hour.

Auto-merge uses the same approval check and remains pending until the current
fork head has been approved. Approving a head's CI is not agreeing to merge
it: when someone without write access to the base repository — the fork's
author, typically — pushes a new head, auto-merge is turned off and a
merge-queue entry is cancelled, each with a timeline event whose reason is
`push_without_write_access`. Both happen in the write that gives the pull request
its new head; if they cannot be recorded, the pull request stays at the head you
agreed to, and nothing merges. An entry the queue is merging at that moment
merges the head you agreed to or is cancelled as well. A push by a maintainer who can write to the base
keeps both. Re-enable auto-merge or enqueue again once you have looked at the
new head. If the request to enable auto-merge returns an
error, its attempt is cleared. A failed background attempt can retry, but cannot
restore an authorization the user has canceled.

The timeline says who merged a pull request. For auto-merge that is whoever
turned it on, and for the merge queue whoever put the pull request there. A merge
that the server finishes after a restart names no person. The notification of the
people who watch the repository names the same person, and tells them too unless
they pressed the button themselves. The `pull_request.merged` webhook has them in
`pull_request.merged_by`, as GitHub does: `{"id": 7, "login": "alice"}`, or `null`.

An attempt that ends in an error of the server, or with the server itself, is made
again about every ten minutes, without another review or check to wake it. One that was refused, for a
conflict for example, is made again when the pull request changes, and otherwise
about once a day.

### Issues a merge closes

A pull request that says in its description which issues it settles closes them when
it is merged into the default branch: by hand, by auto-merge or by the merge queue.

```markdown
Closes #12, fixes #15 and resolves #16.
```

- The words are `close`, `closes`, `closed`, `fix`, `fixes`, `fixed`, `resolve`,
  `resolves` and `resolved`, in any case, and a colon may follow. Each number needs a
  word of its own: `Closes #12, #15` and `Fixes: #12, #15` close the first one.
- They are issues of the same repository. `owner/repo#12`, a number without such a
  word and the number of an issue that is not there do nothing, and nor does a merge
  into another branch.
- What is written in code, in HTML and its comments, or as a link does not count, so a
  template may explain the words in a comment. `Closes \#12` closes nothing either.
- The sentence around the words is not understood: `This does not fix #12` closes the
  issue. Quoted and struck-out text counts too, and so do table cells and the items of a
  checklist, whether they are ticked or not.
- One merge closes up to 50 issues, the first ones named.

Which issues those are is settled when the merge begins. A later change of the
description closes no others. An issue that was closed already stays as it was, and one
that somebody opens after the merge has begun stays open.

The page of the issue says "Closed by pull request #45", and the API answers
`closed_by_pull_number` with the issue until it is opened again. The `issue.closed`
webhook is sent as when somebody closes it by hand, and its `sender` is whose merge it
was. A server that stops just after it has closed the issue may not send it.

Once the commit is on the branch, no issue keeps the pull request from being merged. If
the database refuses to close one, the server closes it within about ten minutes; the
webhook then has no `sender`.

## Release drafts

Draft releases and their notes, files and provenance attestations are visible
only to repository writers. Other readers receive the same `404` as for a
missing release or asset; lists and totals omit drafts. Publishing makes them
visible to repository readers, and returning a release to draft hides them
again. Release API responses, including downloads, use `private, no-store`.
A CI job token does not grant writer permissions: a workflow reading a draft
needs a session or PAT with repository write access.

A release that was being published when the server stopped, or lost its database,
is left as a draft as well. Send the same request again, or publish the draft.

Webhooks hear nothing of a draft, neither when it is saved nor when it is
deleted. `release.created` is sent when a release becomes public: once for one
created without a draft, and each time a draft is published. Editing a published
release sends nothing.

## LDAP names

A directory does not tell `alice` from `Alice`, so a person signs in to a
directory account with its username in any case, also after the directory has
changed how it writes the name. Two accounts that already differ only in case are
kept apart: each is signed in to under its exact username, and the server names
the pair in its log at startup.

Accounts, organizations and bots share an owner namespace. Creating a bot or
organization checks enabled LDAP directories before taking a locally free name,
so a directory member can still sign in for the first time. A reserved name
returns the same `409` as a locally occupied name. As with registration, this
lets a caller learn that a name is reserved without distinguishing a local
account from a directory member. If a configured directory
cannot answer, creation fails with `502`; each directory lookup has a ten-second
timeout. Instances without LDAP do not make a network request for this check.
The host-side `create-admin` command remains a trusted operator action and does
not query LDAP.

Organization visibility accepts only `public` or `private`. An invalid PATCH
changes nothing, including other fields supplied with it. Unknown values from
older data are treated as member-only; startup warns about the first 100
affected organizations so an owner can choose a valid visibility explicitly.

## Browser sessions

Deactivating an account revokes its existing sessions and pending address-change
links. Reactivation does not restore them. PATs, SSH keys and passkeys are
suspended while the account is inactive and become usable after reactivation.

What the account set going stops with it. In its personal repositories no
schedule runs, no mirror is synced in either direction and no deploy key opens
anything until it is active again; an organization's repositories go on. An
import it started writes nothing more and ends as failed: start it again to go
on from there. An auto-merge it enabled is called off. A CI job already running
finishes, but gets no new workload identity in its name. It is sent no
notifications, and finds none from that time when it is back.

The login form offers **Remember me for 30 days** for password, passkey and SSO
sign-in, including accounts with a second factor. Checked sessions renew on
page navigation, at most once every five minutes, for thirty days of inactivity.
A session requires a new login after ninety days even when used every day.
Background notification polling does not renew it, and renewal does not extend
the ten-minute sudo window for sensitive account changes.

With the checkbox clear, the auth cookie has no persistent lifetime and the
signed token expires within seven days. Browsers may restore session cookies
when restoring a previous browsing session; use **Sign out** on a shared device.
Sign out invalidates the account's sessions on every device, as before.
Whatever ends those sessions, a replaced password included, also ends a sign-in
that still waits for its second factor: it starts again from the first step.
An open page stops receiving live notifications and job logs at that moment, and
a job log also closes when its reader loses the repository: removed from it or
from its organization, or the repository deleted or given to somebody else. A
change made with a server command reaches open pages within 30 seconds.
Existing sessions and API clients that omit `remember_me` keep their previous
seven-day policy; a fresh login is needed to select the new behavior.

Renewal requires the current HttpOnly session cookie, a remembered login and
same-origin checks. A bearer token or PAT alone cannot renew a session. Deploy
the browser UI and API on the same origin: a cross-site UI configured through
`PLOMBIR_GIT_CORS_ORIGINS` cannot renew a `SameSite=Strict` cookie that its browser
withholds. No weaker cookie setting or bearer refresh fallback is introduced.

A live browser cookie and an explicit signed session credential must name the
same account. Conflicting credentials are refused before the requested action
runs (`401`, API reason `identity_conflict`). The UI rechecks the browser's
account and discards the old account's forms; it does not repeat the action or
sign out the newly selected account automatically. A proxy's HTML `401` is not
treated as confirmation of sign-out.

This check applies to mixed session credentials. A tab sending only its cookie
uses the account currently selected in that browser. Use separate browser
profiles to keep simultaneous accounts independent.

## Sensitive account actions and MFA

For an account with MFA enabled, changing or disabling its authenticator,
regenerating backup codes, changing its password or recovery email, and deleting
its account require a recent proof of the **existing** factor. Password alone
cannot remove MFA. The shared confirmation dialog accepts password plus TOTP or
an unused backup code, or an existing passkey with user verification. Provider
reauthentication still completes the account's MFA challenge. Confirmation lasts
10 minutes; remembered-session renewal never extends it.

Changing or resetting a password (including an administrator reset), or an
operator reset of login factors, cancels pending account-email changes.
Following an address-change link consumes it and changes the address in one
transaction; a failed write leaves the link available until expiry or
revocation. Completing an address change invalidates reset links sent to the
previous address. Link issuance rechecks the account snapshot under the same
lock, so a request already in flight cannot recreate an invalidated link.
Signing out alone does not cancel pending address changes.

An address identifies one account. It is stored bare and in lower case, and
looked up the same way, so `Alice@Example.com` and ` alice@example.com` are the
address `alice@example.com` already has; `Alice <alice@example.com>` is refused.
Upgrading rewrites existing addresses. Accounts that turn out to share a mailbox
are never merged: one holds the address, the others keep their old spelling,
sign in by username or by that exact spelling, and are named in the server log
and in the audit log as `user.email_shared`. The mailbox stays theirs as well: if
the account that holds the address leaves it, nobody new can register it or move to
it, and one of them may, by changing its address to the usual spelling.

Five wrong passwords lock an account for 15 minutes on every door at once. A
wrong password during those minutes does not extend them, and after them the
count starts again. An
account without a password here — one that signs in through an identity
provider, or a bot — is refused with the same `401` as an unknown name and is
never locked by it. A directory account is locked by wrong passwords only where
the directory is asked: the web login and the confirmation dialog.

An operator factor reset revokes sessions, enrolled and pending TOTP material,
unused backup codes, passkeys and pending address changes in one commit with
its notifications. A failure rolls back the whole reset. Passkey login and
step-up completion require the account generation proved before the assertion;
a factor reset during the ceremony cannot produce a session after that reset.

The same check protects issuance of personal and bot tokens, SSH and signing
keys, repository deploy keys, passkey registration and removal, linking and
unlinking an SSO identity, runner registration, agent-run profiles, and
administrator actions that create users, grant administrator status, reset
credentials or configure providers.
PATs cannot use these login-session-only routes. Ordinary Git/API automation and
emergency revocation of PATs and SSH/signing/deploy keys retain their existing
permission checks; they do not acquire interactive MFA prompts.

Fresh proof is bound to the enrolled authenticator. A password-only session
issued before MFA enrolment, or a session that proved a retired authenticator,
must confirm again before a sensitive action. Existing MFA sessions issued
before this change also confirm once. Rotating the encryption key for stored
TOTP secrets similarly retires their sudo proof. Sessions remain usable for
ordinary work; enabling MFA does not sign out other sessions. Use sign-out to
revoke all browser sessions if an account may already be compromised.

First enrolment still requires the local password and a code from the new
secret, or provider/passkey sudo for a passwordless account. Promotion checks
the exact pending secret and account generation in the same transaction as the
backup-code set. Concurrent setup cannot replace the verified secret. After
initial enrolment or rotation, confirm with the new factor when next asked.
Losing both the authenticator and all recovery methods requires administrator
recovery; knowing the password alone is deliberately insufficient.

The security page reads the explicit MFA-enabled flag, independently of backup
code history. Disabling MFA revokes unused codes; used rows remain as history
and do not mean the factor is still enabled. The backup status API returns
`mfa_enabled` and `replacement_count` alongside the existing counts; `total`
includes historical used rows. The page shows unused codes and used-code
history separately, and uses the configured replacement count for re-issuance.

Repository and organization access administration also requires a login session
with fresh proof: collaborators, membership and teams, visibility changes,
transfer/deletion, webhooks, pull/push mirror configuration, branch/tag protection,
CI secrets and deployment environment policy. Administrator unlock/deletion of
accounts, organizations, SSO providers and runners, and deletion of a bot with its
repositories have the same guard. The existing resource/role check runs first;
inaccessible private resources retain their uniform 404 response.

For an MFA account the proof must cover its **current** factor, even if a password
was entered recently. A completed MFA login/step-up or verified passkey starts the
ten-minute window; another prompt is unnecessary while that proof remains fresh.
After it expires, the SPA asks for confirmation and retries the refused action once.
An account without a password confirms with a passkey or through any provider it is
linked to that is switched on, whichever one it was created through.
PATs cannot perform these security-administration writes, even with `repo` or
`admin` scope. This is an API compatibility change in 0.4.1. Mixed metadata and
visibility patches are refused as a whole; supplying a visibility field requires
proof even if its current value happens to match. Ordinary description/default
branch/name edits, Git/API work, CI runtime operations and CI variable automation
retain their role/scope checks. Maintenance/banner settings and emergency credential
revocation retain their existing policies.

An organization's repositories are brought in by its owners and admins. Creating,
forking, transferring and importing into the organization ask for one of those
roles; a plain member is answered `403`, whichever door they use, and works in the
repositories a team or a collaborator grant opens to them. An owner can open all
four doors to the members with "Members can create repositories" in the
organization's edit form (`members_can_create_repos` in `PATCH /orgs/{name}`). The
setting is off by default, in organizations created before it existed as well;
only owners see and change it, and each change is written to the audit log.

A name a repository of the organization left behind by a rename or a transfer
keeps leading to that repository, and only an owner or an admin may give it to
another one, whatever the setting says. A repository administrator without that
role may rename to any free name, or take the repository's own old name back. In a
personal namespace the account itself decides.

A member's role is changed in place on the organization's page or with
`PATCH /orgs/{name}/members/{user_id}`; the membership and the team seats stay.
Admins give and take the `member` and `admin` roles, and only owners the `owner`
role. Any member may leave with `DELETE /orgs/{name}/membership`. The last owner
can neither leave, be removed, nor be given a lower role. While the others are
blocked, that goes for the last one who can sign in, who first gives the role to
another member; a blocked owner can be removed. A bot is not counted as an owner: a
bot cannot create an organization or hold the `owner` role in one,
because managing an organization asks for a signed-in session. An organization a
bot already owned before this rule has nobody to manage it unless a person holds
the `owner` role too, and neither has one whose only owner is blocked. **Admin →
Organizations** marks such an organization, and `plombir-git set-org-owner <organization>
<username>` on the server gives it an owner; an instance administrator can also delete it.

A deploy key, a webhook, a mirror and a bot keep working after the person who set
them up has lost their access. So whatever takes access away shows first what the
person leaves behind: removing a collaborator or an organization member, lowering a
permission or a role, removing somebody from a team, deleting a team, and leaving an
organization on one's own. The same step takes it away unless the box is cleared:
deploy keys, webhooks and push mirrors are deleted, a pull mirror is switched off, and
the person's own bots lose their access. What the person could still set up with the
access they keep, as the repository's owner, through their role, a team or a grant of
their own, is not listed and stays.

Three things are listed or pointed out and stay:

- a bot that is itself a member of the organization, when its owner loses a role, a
  team or a grant on one repository. It has its access from its own membership; remove
  the bot from the organization to end it;
- for somebody who leaves on their own, what only an administrator may delete;
- webhooks and mirrors created before their author was recorded. Look through them in
  the settings.

A setting of a repository, such as a key, a webhook, a mirror or a protection rule, that
is being added, changed or deleted while the right to do so is taken away is refused, and
so is a rename, a transfer and a change of who has access: to a collaborator, a member, a
team or the organization itself. Access goes at once for open connections too: a running
`git-lfs-transfer` session and an open job log ask for it again. A `git` transfer that
has begun goes on to its end, and a mirror pass that is running may finish; neither is
let in again.

Removing an organization member clears that organization's team grants in the same
transaction. A later invitation cannot restore old team privileges. Adding someone
to a team requires current organization membership, serialized against removal;
legacy dormant grants are discarded on re-invitation and excluded from team lists.
Direct repository collaborator grants remain separate and must be revoked separately.

Repository transfer preserves collaborators, keys, webhooks, mirrors, CI secrets,
variables, environments and protection rules. Before it is made the page lists the keys,
webhooks, mirrors and bots of those who lose their access with it, such as members of the
organization the repository leaves, and offers to take them away in the same step. Review
the other integrations when moving ownership; old/new owners and collaborators receive security notices according to
their settings. Revoking repository access cannot retract copies already made,
including private forks and local clones. A private fork creates a security notice
for the source owner; it grants no continuing access to new source changes.

Nobody can open a deleted repository any more, but what was written in it stays in
the database for as long as the account that owned it: issues, pull requests and
their comments, the wiki, milestones, the rules of protected branches, pipelines with
their logs, and what is known of its packages, container images and LFS objects,
whose files went with the repository. When that account is deleted all this goes
too, also that of repositories deleted long before. The answer does not wait for it:
the account and its repositories are gone by then, and the rest is deleted in
portions in the background. If the server stops meanwhile, that goes on within a
minute or so of the next start. A deletion of an account that is refused or fails
takes nothing of this away. What earlier versions left behind for accounts already
deleted is not touched.

A repository is not renamed, transferred or deleted while a release, a release
file, a package version or unused LFS objects of it are being removed, while an
uploaded release file is being stored, or while the hourly clean-up goes through
its container images: the request answers `409` and can be repeated once that is
done. A release file that is still arriving is in nobody's way, and is stored
under the name the repository has once it is there. The other way round, such a
removal or upload answers `409` while the repository is being moved, deleted or
imported into, and the clean-up passes over it until its next round. An import that
waits for its source counts as one under way. The `409` names the import, and
whoever administers the repository or the server can cancel it with
`DELETE /api/v1/imports/{id}`, which frees the repository and leaves the import
to its importer as failed. An import that waits also ends within half a minute of
its importer being disabled or losing the right to write to the repository. A
removal or
upload that failed and could not clean up at once is settled before the repository
moves.

The same holds for LFS objects, package versions and container images. One that is
still arriving does not keep the repository from being renamed or transferred, and
is stored under the name the repository has once all of it is there; while it is
being stored, a rename, transfer or deletion answers `409`. An upload that arrives
while the repository is being moved, deleted or imported into waits up to ten
seconds for that to end, and then answers `503`: it can be repeated as it is. It
is not a `409`, because `twine --skip-existing` and `nuget push --skip-duplicate`
take that for a version that is already published.

A `git push` goes the same way. While its commits are arriving the
repository can be renamed, and the push is refused then if its address is no longer
the repository's. From when they are all there until the branches are written, a
rename, transfer or deletion answers `409`. A push that meets one of these, or an
import into the repository, waits up to ten seconds and is then refused: over HTTP
with `503`, over SSH with the reason in the answer git prints. Nothing of a refused
push is written, and it can be repeated.

A change of a file, a branch or a tag through the website or the API waits and is
refused like a push, and is a `404` when its address is no longer the repository's.

A rename or a transfer never takes the place of another repository: an address at which
one is being created or forked is a `409`. Some file systems, NFS among them, may not be
able to rename a directory only where nothing has the new name. There the server looks
whether the name is free and renames then.

What a push starts afterwards, such as pipelines, webhooks and the update of open pull
requests, goes to the repository it was made to, under the name that one has by then.

What the API reads from the files and commits of a repository is from the one the
request was let in to. If that is renamed or transferred before the answer is there,
the answer is the one its old address gives from then on: `308` to the new address for
whoever may read it there, and `404` for everybody else. A fork is read where it is by
then: for a comparison, for a pull request's changes and for the commits a pull request
gets from it.

A clone, a fetch, an archive and the download of a large file can take hours, and do not
keep a repository from being renamed. One that has begun goes on from the repository it
began with, on a server that runs on Linux; the LFS files an archive carries are looked
up where the repository is by then. One whose repository loses its name while it is let
in is answered as at an address without a repository.

The runner in the server works from the repository its pipeline was started for, also
when that is renamed before the pipeline ends. While the rename lasts the pipeline waits
for up to ten minutes; one whose repository cannot be opened fails, and its jobs say why.
An import that is started for a repository
which gives up its name at that moment answers `503` and starts nothing.

## Tech stack

| Layer | Choice | Version |
|-------|--------|---------|
| Async runtime | tokio | 1.x |
| HTTP | axum + hyper | 0.8 / 1 |
| SSH server | russh | 0.60 |
| Git objects | gix (gitoxide) + `git` CLI gateway | 0.90 |
| ORM | SeaORM (SQLite / PostgreSQL / MySQL) | 1.1 |
| Auth | argon2 + JWT | — |
| TLS | rustls + tokio-rustls | 0.23 / 0.26 |
| Logging | tracing + tracing-appender | 0.1 / 0.2 |
| CLI | clap | 4.x |
| Frontend | SvelteKit (adapter-static, SPA) + Svelte | 2 / 5 |
| Coverage | cargo-llvm-cov | — |

> Git object operations use a hybrid of `gix` and a `GitCommandGateway`: pack,
> rebase, archive and some diff/GPG paths still shell out to the `git` CLI
> while the corresponding `gix` capabilities mature.

### Repository permission decisions

Read and write grants are checked against the database on each authorization
check. Positive decisions are not cached across requests, so a late lookup cannot
restore a revoked cache entry and another database pool or server process cannot
continue using an old grant. Repeated refusals alone are cached for five seconds;
new access granted through another pool may take that long to become available.
An authorized request therefore performs fresh, indexed grant lookups. This does
not turn an authorization check followed by Git work into an atomic transaction:
a request already admitted before revocation may still finish, and callers must
supply a current repository model when checking visibility and ownership.

### Private fork pull-request sources

Opening a pull request from a private fork requires write access to that fork.
The author must retain that permission for later head updates, diff fetches, CI
and merges. Revoking it, downgrading it to read, or deactivating the author
freezes the PR at its last authorized head. Returning write access allows the
next branch synchronization to resume updates. Existing PRs opened by mere
readers of private forks also freeze after upgrading. Public forks and
same-repository PRs keep their existing behavior; a personal comparison still
requires only read access to both repositories.

A frozen diff reads only objects already fetched into the base repository and
reports `head_source_unavailable: true`. It never falls back to the fork's refs.
The head is copied into the base repository when the pull request is opened and
on every push to its branch. A pull request older than that may have one that
was never fetched, or that an earlier version deleted as unreachable; the diff
then returns HTTP 409 with `reason: head_source_unavailable`. Merging a frozen PR returns the same refusal;
auto-merge remains pending, and a merge-queue entry fails without starting CI.
An entry fails the same way when whoever queued it was deactivated or may no
longer write to the repository; for a bot, its owner's account counts too.
Approval of fork CI is a separate requirement and never replaces source rights.

Already copied objects are not erased by revocation. A source administrator can
stop future publication by removing the author's write access or the source
branch. A dedicated source-side revocation UI and notification on opening such
a PR remain follow-up work; this change does not grant access to private base
repositories to source administrators.

Repository permission grants are read from the database on each check. There is
no cached allowance that survives revocation, but a concurrent synchronization
that already passed its check can still advance the recorded head once. Checking
source rights and updating the head are not an atomic revocation barrier.
Base readers can see that the source is unavailable, but not whether this was
caused by an account change, permission change or repository removal.
Having created a fork in an organization grants nothing by itself: once its
creator no longer holds an admin or owner role there, opening a private-source PR
from it requires a write/admin grant or a team that permits writing.

### Commits a pull request keeps

A pull request goes on showing its changes and its reviews after its branch, or
the whole fork, is deleted, force-pushed or merged. The server holds the commits
it needs on refs of its own in the base repository, `refs/plombir/pr/<id>/`:
`head`, the `base`, `merged-head` and `merge` of a merged one, `publishing` and
`landed` for how far its merge got, and `review/<commit>` for a head that a
force-push replaced and for any other commit a review names. No client is
shown these refs or may write them over HTTP or SSH; an archive or the Content
API answers for a commit that only they hold as for one that does not exist, and
a new fork does not receive it.

The same holds for a partial clone (`--filter=blob:none`): file contents that
only a pull request holds are not served to it. Check out a branch before it is
force-pushed or deleted if you will need its files afterwards.

Nothing the server runs deletes a commit, whether something holds it or not:
its `git gc` repacks and never prunes. The refs are what lets a repository be
pruned one day without its pull requests losing anything.

A pull request is given a new head only once the head is on its ref, and together
with it loses the consent to merge that does not cover it. If either fails, the
push stands and the pull request stays at the head it had; the server
tries again within seconds, with every later push to the branch, and once a day.
What the head owes its watchers, a webhook and a pipeline, it gets then, once.
When it succeeds that late, the record of the pushes says whose the head is. If it
does not, auto-merge is switched off and a merge-queue entry cancelled, as after a
push by somebody who may not write to the base repository.

A merge puts the tip it is made onto, the head it is made from and the commit it
becomes on their refs before it moves the base branch; if it cannot, it fails and
the branch stays where it was. A merged pull request names the head that was
merged, even if it had not caught up with its branch before. A merge that reached the base branch but was not recorded, because
the server stopped or the database refused the write, leaves the pull request in
the `merging` state. Every ten minutes, and with the next attempt to merge it,
the server looks what became of a merge that no server is at work on, and marks
the pull request merged or opens it again. A merge that reached the base branch
counts as merged even if the branch was rewritten or deleted since; it is never
made a second time. A merged pull request can be neither opened again nor closed:
such a `PATCH` returns HTTP 409. In v0.4.6 and older it could be; a pull request
left open or closed by them although it was merged is not merged again or deleted,
and within ten minutes it is `merged` again, without new events or webhooks.

A closed pull request stays at the head it had, whatever is pushed to its branch.
Opened again, it goes to the tip the branch has by then, also when the branch is in a
fork: its commits, its diff and its CI are those of the new head, and
`pull_request.synchronize` is sent. Approvals given for the old head do not count for
the new one, and auto-merge stays off: closing turned it off. If the branch is gone,
the pull request opens at its old head, cannot be merged, and follows the branch as
soon as somebody pushes it again. A push that arrives while a merge is under way is
followed as well if that merge does not take place.

"Delete the branch after merge" keeps the branch if another open pull request
comes from it or goes into it, and the answer to the merge says which
(`head_branch_kept`). So of two pull requests on top of each other, the upper one
stays usable after the lower one is merged.

A branch that open pull requests of its repository go into cannot be deleted in any
other way either: the branches page and `DELETE …/branches/{branch}` answer HTTP 409,
and `git push` refuses that one deletion, also when it is half of a rename. Merge or
close the pull requests first. A closed pull request whose base branch is gone cannot
be opened again until the branch is back. A pull mirror is the exception: its branches
come and go with the original.

In one case the server cannot tell: it stopped at the very moment it moved the
base branch, and the branch does not contain the merge now. An interrupted merge
of v0.4.6 or older is such a case as well. The pull request then stays `merging`,
and an attempt to merge it returns HTTP 409. Its page says so and offers a writer
two buttons: see whether the commits are on the base branch or were taken off it,
then close the pull request, or open it again to merge it. In the API that is
`"merge_undecided": true` in
`GET /api/v1/repos/{owner}/{name}/pulls/{number}`, and `PATCH` of the same address
with `{"state": "closed"}` or `{"state": "open"}`. While a merge is under way that
request is refused with HTTP 409 too.

A repository is not renamed, transferred or deleted while one of its pull requests is
being merged, and neither is the fork the pull request comes from while its commits
are fetched: the request answers `409` and can be repeated once the merge is made.
The other way round, a merge answers `409` while the repository is being moved,
deleted or imported into. Auto-merge and the merge queue come back to it by
themselves, at once when it was a rename or a transfer. The queue of a repository
stands still while the repository is busy. An entry whose fork is busy keeps its
place, the ones behind it are served, and it is given up after an hour. While the queue puts an entry together, a
rename, transfer or deletion of either answers `409` too.

Of two merges into one branch at the same moment, whatever their strategy, one may
find that the branch has moved. It returns HTTP 409, nothing is merged, and the
pull request stays open: send the request again. Auto-merge does that by itself.

A merge made with the rebase strategy goes onto the tip it was replayed onto. If
the base branch was moved, put back or deleted meanwhile, it returns HTTP 409 and
the branch stays as it is.

A review or a review comment that names a commit (`commit_id`) must give the
full id of a commit of its own pull request: its head, a commit the head
contains, or one of a head that was replaced since. For a merged pull request it
may also be the tip it was merged onto or the commit it became, but no other
commit of the base branch. Any other value returns HTTP 400. Without `commit_id` a review is about the current head. An import keeps the
comments of the source, but leaves out a commit that the pull request does not
contain, such as one of a head that was force-pushed away there.

Pull requests older than these refs get theirs from a pass that runs an hour
after the server starts and then once a day. It puts every commit that pull
requests name on a ref, fetching the head of a pull request from a fork where
that is still possible, and logs the pull requests whose commits are gone or
could not be held. It also removes the
scratch refs of an operation whose process died a day ago or more.

Deleting a pull request deletes its refs. One that is being merged is not deleted:
the request returns HTTP 409, and nothing of the pull request is lost, its
attachments included. A pull request imported from another
service also keeps the head the import stored under `refs/imported-pulls/`.

### Git HTTP admission after uploads

Both smart HTTP POST endpoints authorize before reading request bytes and again
after the complete body is staged. The second check resolves the same credential
again (same account and credential kind, and the same PAT id), validates session
generation/account standing, reloads token scopes and repository restrictions,
and rechecks access to the same repository id at the requested canonical address.
An expired or revoked credential cannot become an anonymous fetch or another
credential from the other Basic-auth field. Refusals keep the existing Git
401 Basic challenge and 404/403 concealment rules; a PAT that has lost the
`repo` scope is a `403`. Push also reloads branch/tag
protection, mirror restrictions and token restrictions before protocol work.

This closes revocation during body reception, including protocol-v2 fetches.
Permission checks do not use a cached grant. It is not an atomic barrier around
all later Git work: a push already indexing its pack or a fetch already streaming
may complete after revocation. Staging still uses byte and idle limits, without
a total wall-clock deadline. LFS, SSH and registry upload lifetimes are separate
transport contracts.
