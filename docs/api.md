# REST API

[← README](../README.md)

## REST API

All endpoints live under `/api/v1/`. Authenticated routes expect an
`Authorization: Bearer <token>` header, where the token is a JWT (from login)
or a Personal Access Token. These examples continue the
[quick start](install.md#create-a-repository-and-clone-it); `PASSWORD` is the
value generated there. Save that password securely before
closing its shell.

Personal notification settings and delivery tests require a login session;
PATs cannot access the saved Telegram destination. See the
[notification API and fresh-proof policy](notifications.md#api-contract).

### Repository visibility

A repository the caller cannot read and a repository that does not exist both
answer `404` with `NOT_FOUND` / `repository not found`. This applies to
anonymous requests, authenticated outsiders and repository-confined PATs.
The response never supplies another private name or clone URL. Permission to
read does not imply permission to write: a reader denied a write/admin action
still receives `403`. Backend outages remain `5xx`.

A credential of this server that names nothing live — a revoked, expired or
unknown personal access token (`ifp_…`, an agent run's token after the run
ended among them), or a session token past its expiry — is answered
`401 UNAUTHORIZED` / `bad credentials` before any repository lookup, on the
REST API, Git LFS and Git smart HTTP alike, in whichever form it was sent
(`Bearer`, `token`, Basic). It is never served as anonymous, so a public
repository does not answer `200` with anonymous rights and a private one does
not look missing. A request with no credential is anonymous as before, and so
is a stale session cookie: the browser sends it to every page, and the server
drops it rather than lock the browser out.

`POST /repos` and `PATCH /repos/{owner}/{name}` take the visibility as
`is_private`; `private`, the name GitHub and Gitea use, means the same, and a
body with both is a `400`. A repository created without either is public. An
import is the other way round: `POST /imports` creates a private repository
unless it says `"is_private": false`, and never changes the visibility of a
target that already exists.

The browser uses the same full-page 404 for hidden and missing repositories,
without mounting repository navigation or clone controls. The HTML document
also has status 404 and is sent with `Cache-Control: private, no-store`.

Git smart HTTP and Git LFS retain credential discovery: an anonymous request
gets the same `401` for a hidden or missing repository so the client can ask its
credential helper. An authenticated outsider gets `404`. SSH user/deploy keys
receive the same non-zero failure and `repository not found` message for a
hidden or missing target. These rules conceal existence through response
status/body; they do not promise indistinguishable network timing.

### Links to the web app (`html_url`)

Repositories, issues, issue comments, pull requests, review comments, pipelines
and releases carry `html_url`: the page a person opens to see that resource.
It is part of the contract — build links from it, not from the web app's
routes, which may change. The answers that create, read and list these
resources carry it, and so do the edits of issues and of both kinds of
comment.

- The base is `[server].external_url`, and nothing else. Without it the field
  is **absent** — never a relative path, and never a guess from the request's
  `Host`.
- A comment's link is its issue or pull request page with a fragment:
  `…/issues/7#comment-42`, `…/pulls/3#review-comment-9`.
- A pipeline and a release have no page of their own; the link is their list
  with a query parameter: `…/pipelines?pipeline=12`, `…/releases?release=5`.
- The owner and repository are spelled as the request named them,
  percent-encoded.

```bash
# Login → returns a JWT
TOKEN="$(curl -fsS -X POST "$BASE_URL/api/v1/users/login" \
  -H "Content-Type: application/json" \
  -d "$(jq -n --arg login testuser --arg password "$PASSWORD" \
    '{login:$login,password:$password}')" | jq -er '.token')"

# Create a repository
curl -X POST "$BASE_URL/api/v1/repos" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"myrepo","description":"test repo","auto_init":true}'

# Open an issue
curl -X POST "$BASE_URL/api/v1/repos/testuser/myrepo/issues" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"title":"Bug report","body":"Something is wrong","labels":[]}'

# Open a pull request after pushing a feature branch
curl -X POST "$BASE_URL/api/v1/repos/testuser/myrepo/pulls" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"title":"Add feature","body":"Description","head":"feature","base":"main"}'
```

The full API is documented via OpenAPI. `/api-docs/openapi.json` is protected
by default and requires a session, a JWT or a PAT; load it into Swagger UI,
Redoc or a client generator:

```bash
TOKEN="$(curl -fsS "$BASE_URL/api/v1/users/login" \
  -H 'Content-Type: application/json' \
  -d "$(jq -n --arg login testuser --arg password "$PASSWORD" \
    '{login:$login,password:$password}')" | jq -er '.token')"

curl -H "Authorization: Bearer ${TOKEN}" "$BASE_URL/api-docs/openapi.json"
```


### Fresh proof for access administration (0.4.1)

Repository collaborator, organization membership/team, webhook (repository,
organization and system), mirror, branch/tag protection, CI secret/environment
writes, repository transfer/deletion and organization deletion require a browser
login session with fresh sudo proof. A PATCH containing `is_private` (repository),
`visibility` or `members_can_create_repos` (organization) uses the same rule,
including a mixed or no-op patch.
Admin unlock/account/org/provider/runner deletion and bot deletion are guarded too.
MFA-enabled accounts must have proved their current factor. Failure is `403` with
`error.reason = "sudo_required"`; a revoked session is `401 session_revoked`.
Resource authorization precedes this check, preserving the private/missing 404 envelope.
PATs are rejected on these writes regardless of scope; clients must not retry with a
PAT or treat the refusal as success. Ordinary operations, CI variables and emergency
credential revocation retain their existing role/scope contract.

### What a text field accepts

The limits are the same on SQLite, PostgreSQL and MySQL, and past them the
answer is a `400` that names the field:

- a title or a name holds 255 characters, a body 65 536;
- a new branch or tag holds 255 bytes, `refs/heads/` or `refs/tags/` included.
  `git push` refuses a longer one too. A longer ref that already exists can
  still be read, pushed to and deleted;
- no text contains a NUL character (`\u0000` in JSON, `%00` in an address). A
  file may hold one, whether it is written through the contents API or uploaded
  — a release asset, an LFS object, an artifact, a package — and whatever
  `Content-Type` it is sent with. Its name may not, and neither may the
  description or another field read out of a package.

### Repository overview (0.4.4)

Four read endpoints serve the repository home page. Each takes `?ref=` (a
branch, tag or commit; `HEAD` by default), needs read access to the
repository like `GET .../tree`, answers `400` for a malformed ref and `404` for
an unknown one, and is bounded: when it stops at its limit it says
`"complete": false` instead of reading the whole history or tree.

- `GET /repos/{owner}/{name}/tree/commits?path=` — the commit that last gave
  each entry of a directory its current content, as
  `{"entries": {"<name>": {sha, author, date, message}}, "complete": bool}`.
  The walk reads at most 10 000 commits, newest first; an entry it did not
  reach is absent. `400` when `path` is a file, `404` when it is missing.
- `GET /repos/{owner}/{name}/commit-count` — `{"count", "complete"}`; counting
  stops at 100 000, and `complete: false` then means "at least".
- `GET /repos/{owner}/{name}/languages` —
  `{"languages": [{"name", "bytes"}], "complete"}`, largest first. Languages are
  told by file name and extension; data and prose (JSON, YAML, Markdown) are
  not counted, nor are vendored, generated and documentation paths
  (`node_modules/`, `vendor/`, `third_party/`, `dist/`, `docs/`, `*.min.js`,
  `*.d.ts`). At most 200 000 tree entries are visited.
- `GET /repos/{owner}/{name}/files` — `{"paths": [...], "complete"}`, every file
  path of the tree, at most 50 000; the list behind "Go to file".

### Instance administration (0.4.3)

`PATCH /admin/settings` keeps its contract: an instance administrator, an
admin-scope PAT included. A change is now recorded in the audit log as
`admin.update_settings` with the values before and after, and every
administrator is notified that maintenance mode or the banner changed; the
notice does not carry the banner text. A PATCH that changes nothing records
nothing.

While maintenance mode is on, a leaked credential can still be withdrawn:
`DELETE /users/tokens/{id}`, `DELETE /users/bots/{bot}/tokens/{id}`,
`DELETE /users/ssh-keys/{id}`, `DELETE /repos/{owner}/{name}/keys/{id}` and
`POST /users/logout` (which ends every session of the caller) pass, with their
usual authorization. Every other write, sign-in included, still answers `503`.

`PATCH /admin/users/{id}` and account deletion answer `409` when they would
leave the instance without an active administrator — an administrator account
that is active, not being deleted and not a bot. That holds for two such
requests at the same time as well. An administrator locked out after failed
sign-ins still counts. If the only administrator is locked out or cannot sign
in, run `plombir-git create-admin` on the host to promote or create another.

Where one string names a person (`allowed_push_users`, `allowed_users`,
`allowed_approvers`, an issue's `assignee`), it is a username, also when it
consists of digits: `"12345"` is the account called 12345. An id is written
`"#12345"`, or sent in the field made for it (`allowed_push_user_ids`,
`allowed_user_ids`, `allowed_approver_ids`, `assignee_id`, `user_id`).

Team membership creation now rejects a user who is not a current organization
member with `400`; removal from the organization deletes its team grants atomically.
Adding a user who is already a member of the organization or of the team, and
creating a team whose name the organization already uses, answer `409` and change
nothing. `PATCH /orgs/{name}/members/{user_id}` with `{"role": "owner" | "admin" |
"member"}` changes a role; `DELETE /orgs/{name}/membership` takes the caller out.
Both ask for the same recent sign-in as the other membership writes, and both
answer `409` when they would leave the organization without an owner.

`GET /repos/{owner}/{name}/collaborators/{id}/left-access` and
`GET /orgs/{name}/members/{user_id}/left-access` list what a person would leave
behind: `left` is what a removal can take along, `unattributed` what has no recorded
author and stays. `?revoke_left_access=true` on the matching `DELETE` removes the
person and everything in `left` in one transaction and answers `200` with `revoked`.
Without the parameter both `DELETE`s behave as before. Webhooks and mirrors carry
`created_by_id`, `null` when their author is not known. The right to remove a member
or change a role is decided when the change is made: a role that changed while the
request was on its way answers `403` or `409`.

`GET /orgs` lists the caller's organizations with `viewer_role` and
`viewer_can_create_repositories`, and `GET /orgs/{name}` answers a member the same
two; `POST /repos`, a fork, a transfer or an import into an organization where the
latter is `false` is refused with `403`. It is `true` for owners and admins, and
for members once an owner sends `{"members_can_create_repos": true}` to
`PATCH /orgs/{name}`. Only owners receive that field back; from anybody else a
patch that contains it is refused whole with `403`. A name that still redirects to
another repository is refused to a member with `403` even then.
