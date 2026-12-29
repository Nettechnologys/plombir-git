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

The same holds where a repository is named outside the path. A pull request or
comparison whose `head` is `owner:branch` gets one `400` for an owner without
such a repository and for one whose repository the caller cannot read;
`POST /imports` gets the `403` of a namespace that is not the caller's, whether
or not the target exists; `GET /repos/{owner}` answers `404` for a private
organization the caller can see nothing of. `GET /artifacts/{id}` is `404` once
the repository is deleted, and no longer carries `file_path`. The lists of
one's own tokens, agent profiles and agent runs leave out the name of a
repository the reader can no longer read. A pull request says in
`head_repository` which fork its `head_branch` is in only to those who can read
the fork; `head_repo_id` tells everybody that it is one. A token confined to
repositories is not redirected to the new address of one outside its list.

On a public repository, who has access is told only to those who can write to
it: `GET …/collaborators` needs write access, and the branch and tag protection
rules and the deployment environments, which every reader may list, come without
`allowed_push_users`, `allowed_push_user_ids`, `allowed_users`, `allowed_user_ids`,
`allowed_approvers` and `allowed_approver_ids` for anyone else.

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

A live personal access token without the scope a door needs is answered `403`
with the reason, on public and private repositories alike. Over Git smart HTTP
that is the `repo` scope: a token without it does not read even a public
repository, which needs no token at all. Each such refusal is in the audit log
as `agent.scope_denied`.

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

So do the package registries, because `mvn`, `dotnet` and `cargo` send their
credentials only after they are asked. On the addresses a package client reads
under `/repos/{owner}/{name}/packages/` — the index of each format and the file
downloads — an anonymous request, or one whose credentials are not valid, gets
the same `401` for a hidden and for a missing repository, with
`WWW-Authenticate: Basic`, or `Cargo login_url="…"` for cargo; an authenticated
outsider gets `404`. The JSON API of the web interface beside them (`/packages`,
`…/{type}/list`, `…/{type}/{package}` and its versions) keeps the `404`, except
`…/npm/{package}`, which is the npm client's own address. A browser gets the
`401` without the header, so that it does not open a password window. The
container registry under `/v2/` follows the distribution specification: `401`
with a `Bearer` challenge both for an anonymous client and for a token that does
not cover the repository, whether or not it exists.

A client asks `/v2/auth/token` for a registry token at every pull and push. One
request may name up to 64 scopes, in several `scope` parameters or in one with
spaces, and each is granted on its own. Requests without a credential or with
an access token are limited to 300 a minute per client
(`[rate_limit].registry_token_max`). An account password checked there counts
as a login and shares the budget of the web login, so use an access token for
`docker login` on a build host.

A registry token lives five minutes and ends earlier with the credential it was
issued for: with an access token when that is revoked or expires, with a password
when it is changed or reset or the account signs out. The next request with it is
refused with `401`, to a public repository as well, and the client asks for a new
token with the credential it has. Turning on a second factor signs nobody out and
ends no registry token either; the password gets no new one from then on. A signed
address of a Git LFS object follows the same rules.

A package client signs in with a personal access token with the `repo` scope as
the password; the account password is not accepted. For cargo the token is the
whole credential, and a registry that requires signing in — the `config.json` of
a private repository says `"auth-required": true` — also needs a credential
provider in `.cargo/config.toml`:

```toml
[registry]
global-credential-providers = ["cargo:token"]
```

`dotnet nuget push` and `dotnet nuget delete` may send the token as the API key
(`--api-key`); it is read on the publish addresses only, and only when the
request has no `Authorization` of its own. `dotnet nuget delete`, `gem yank` and
`npm unpublish` take a version off the lists without deleting it: its number
stays taken, and the package page can bring it back. If the package has changed
since npm read it, `npm unpublish` and `npm deprecate` get a `409`; run the
command again.

On the addresses of the npm protocol an error is `{"error": "<message>",
"code": "<code>"}`, because npm prints `error` as it is. A browser gets the
envelope of the rest of the API there.

Composer has no command that publishes. Send the archive with any HTTP client,
and name the version in the request when `composer.json` leaves it to the tag:

```bash
composer archive --format=zip --file=package
curl --fail-with-body -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Disposition: attachment; filename="lib-1.0.0.zip"' \
  --data-binary @package.zip \
  "$HOST/api/v1/repos/$OWNER/$REPO/packages/composer/publish?name=vendor/lib&version=1.0.0"
```

A manifest is read from the root of the archive or from its one top directory,
never from a directory below.

A Maven deployment may upload any file named after its version, as
`{artifactId}-{version}[-{classifier}].{extension}`. A POM and a `jar`, `war`,
`aar` or `ear` is read and refused when it is not one; any other file, such as
Gradle's `.module`, a signature or an SBOM, is stored as it came. The checksums
beside a file are compared with it and not stored. `maven-metadata.xml` is
always made from what the registry holds, and for a `-SNAPSHOT` version it
names the newest build.

### Comments

An issue or review comment comes with the files uploaded into it, in
`attachments`: the entries `GET …/issues/comments/{comment_id}/assets` and
`GET …/pulls/comments/{comment_id}/assets` list. A client that has read the
comments has no need to ask for the files of each.

### Reactions

Whoever may comment on an issue or a pull request may react to its comments.
There are eight reactions, under the names GitHub's API has for them: `+1` 👍,
`-1` 👎, `laugh` 😄, `hooray` 🎉, `confused` 😕, `heart` ❤️, `rocket` 🚀 and
`eyes` 👀. The two kinds of comment count their ids apart, so each has its own
routes, `…/issues/comments/{comment_id}/reactions` and
`…/pulls/comments/{comment_id}/reactions`:

```bash
REACTIONS="$BASE_URL/api/v1/repos/you/app/issues/comments/42/reactions"

# React. 201 with the reaction; 200 with the same one if it was there already.
curl -X POST "$REACTIONS" -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"content": "eyes"}'
# {"id":7,"content":"eyes","author_id":3,"author":"you","created_at":"…"}

# Who reacted, oldest first: 20 to a page, up to 100 with `per_page`. A page
# shorter than that is the last one. `content` leaves the others out.
curl "$REACTIONS?content=eyes" -H "Authorization: Bearer $TOKEN"

# Take back your own: 204. Anybody else's is a 404, for an administrator too.
curl -X DELETE "$REACTIONS/7" -H "Authorization: Bearer $TOKEN"
```

A comment carries the sum in `reactions`, so a list of comments needs no request
for each of them: for every reaction it was given the `content`, the `count`, the
names of the first ten `users`, and in `viewer_reaction_id` the caller's own, or
`null`. That is how a bot finds after a restart what it has reacted to.

A reaction goes with its comment and with the account that gave it. It sends no
notification and no webhook. Reactions are to comments only: the text of an
issue, of a pull request or of a review takes none.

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


A request over the rate limit answers `429` with `Retry-After`, the seconds until
the budget is whole again. The limit of a bot account answers the same way.

A request that met other changes to the same data for too long answers `503` with
the code `TRY_AGAIN` and `Retry-After`. Nothing of it was stored, and the same
request may be sent again.

A file saved through `POST /repos/{owner}/{name}/contents/{path}` is in memory until
it is committed, so the server takes 128 MiB of such requests at a time, 32 MiB of
them from one account. One over that answers `503` with the code `SERVER_BUSY` and
`Retry-After`, and nothing of it was stored. Requests of up to 64 KiB are not
counted. One that does not arrive within a minute, and a second more for each
128 KiB of it, is refused with `408`. Manifests pushed to the container registry and
messages to `/mcp` share these limits.

Files wait on the disk until all of them is there, so each upload has a place for that
time: 512 for LFS objects over HTTPS, 256 for packages and the files of releases
together, 64 for attachments. One account may hold 128, 128 and 16 of them; uploads
without an account are counted by address. An upload that finds no place waits up to 20
seconds for one, and is refused then: an LFS object with `429`, the others with `503`,
always with `Retry-After`. Nothing of it was stored. Uploads of up to 64 KiB need no
place. An upload that has its place may take a minute, a second more for each 16 KiB
that has arrived and one pause of `[timeouts].http_idle_secs`; a slower one is ended with
`408`.

A layer that `docker push` has begun to send stays for a day, so that the push can go on.
One account may have 256 of those that are not finished, and they may take a quarter of
the disk that `[server].repo_root` is on, or 20 GiB if that is more. Those to which
nothing has come for an hour make room for others of the same account. One more is
refused with `503`, and what would take more space with `429 TOOMANYREQUESTS`, whose
message `docker push` prints. Whoever pushes, no layers are received when less than 5 % of
the disk or 1 GiB would stay free, unless what the same account has given up makes enough
room. Layers have to arrive at the rate of other uploads.

What runners report of their jobs has 32 MiB of its own. A report waits up to 30
seconds for room before it is answered `503`, and the runner sends it again.

A personal or bot token with an `expires_at` in the past, and a webhook with no
events, are refused with `400`: neither would ever have worked.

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

### A request whose client goes away

A `POST`, `PUT`, `PATCH` or `DELETE` that has arrived whole is carried out to its
end, also when the client closes the connection before the answer: the comment is
saved and the people it names are told, the bot it calls is started, the webhooks go
out and the audit log has its row. So a request that ended without an answer may have
been carried out; look before sending it again.

Any other request ends with its connection. If a token was refused something, the
audit log has the row for it all the same.

A request the client did not finish sending is cut short. A runner that stops waiting
for work is not given a job.

### Downloading a stored file

A package file, a release asset, a layer of an OCI image, an LFS object, an
artifact or a cache of a CI job and an attachment are sent the same way:

- the digest recorded at upload comes in `ETag` and `X-Checksum-Sha256`, and the
  file is checked against it while it is sent. If the file on disk is damaged,
  the connection breaks before the last bytes, so a download that ended normally
  is a good one. A file of up to 64 KiB is checked first and answers `500`;
- `Range` with one range answers `206`, so `curl -C -` goes on where a download
  stopped. With `If-Range: <ETag>` the whole file comes if it is not the same
  any more. A range past the end answers `416`, several ranges the whole file.
  Before the first part of a file goes out, the server reads the whole file once
  to check it; after that it remembers the file until it changes or the server
  restarts;
- a file uploaded before digests were recorded is sent whole and without these
  headers.

### Who a webhook is about

Every webhook body has `sender` at its top level: the account that did what the event
tells of, as in GitHub's and Gitea's.

```json
{ "event": "issue.closed", "issue": { "number": 7, "title": "Crash on start" },
  "repository": "team/app", "sender": { "id": 12, "login": "alice" } }
```

It is who acted, not who the issue, the draft or the repository belongs to:

- for `push`, `branch.*`, `tag.*` and `pull_request.synchronize`, whoever pushed or
  changed the branch in the browser. A bot's token names the bot. When a pull request
  is opened again and its branch has moved, it is whoever opened it;
- for a merge made by auto-merge or the merge queue, whoever turned auto-merge on or
  put the pull request in the queue, in `pull_request.merged`, in the `push` of the
  base branch, in the `ci.status` of what that push starts and in the `issue.closed`
  of [every issue the merge closes](features.md#issues-a-merge-closes) alike;
- for `release.created`, whoever published the release;
- for `ci.status`, whoever's the push, the merge or the pull request was that the
  pipeline ran for, or who started or retried it by hand. This is not always the
  `triggered_by` of the pipeline: a merge the server makes later is started for whoever
  set it going, with an approval for example, and the workload identity of its jobs
  names that account.

The `status` of a `ci.status` is `success`, `failed`, `canceled` or `skipped`: the
last one when [every job was skipped](ci.md#when-every-job-is-skipped).

`sender` is `null` when nobody acted: a scheduled pipeline, a merge or a branch move
the server finishes after a restart, a push with a deploy key, which is no account's. It
is also `null` when the account has been deleted since. A pull mirror's pass sends no
`push` event at all. A delivery that is sent again has the body it had the first time.

### Reports from an external CI

A CI that runs elsewhere reports its verdict on a commit with a token of an
account that may write to the repository:

```bash
curl -X POST "$BASE_URL/api/v1/repos/you/app/webhooks/external/ci" \
  -H "Authorization: Bearer $YOUR_TOKEN" -H 'Content-Type: application/json' \
  -d '{"sha": "<full commit id>", "context": "jenkins/build", "state": "success"}'
```

`state` is `pending`, `success`, `failure` or `error`; `description` and
`target_url` are optional. A second report of the same `context` on the same
commit replaces the first. A `context` with an invisible character, with a space at
either end or not in Unicode's NFC is a `400`. `sha` is required: a report without a full commit id
is a `400`, and one about a commit that no branch or tag of the repository
reaches and no open pull request into it proposes is a `404`. For a pull request
from a fork, report to the repository the pull request is in.

The pull request shows the report, and a [branch protection
rule](branch-protection.md#which-status-checks-count) that names the `context`
counts it: the last one that turns green lets auto-merge and the merge queue go
on. So the token is the permission. `X-Hub-Signature-256`, checked when
`[webhooks] external_secret` is set, only proves that the body came from
somebody who knows the one secret of the instance: it opens no repository, and a
captured request cannot be repeated without the token.

### What a search looks for

`GET /api/v1/search?q=…` finds what holds **every** word of `q`, in any order,
whatever the case of the letters and on any of the three databases. Words in
double quotes have to stand together: `q="login page" crash`. Qualifiers —
`repo:owner/name`, `state:`, `author:`, `label:"good first issue"` — narrow the
result and are not looked for. A query takes at most 50 words and 1000
characters; a longer one is a `400`.

Repositories, issues, wiki pages and code are matched by whole words: `log` does
not find `login`, and `login-page` is the words `login page` together. Pull
requests and users are matched by any part of the title, text or name.

Two differences are left. On MySQL, a code search made up only of words that
MySQL does not index — shorter than three letters, or as common as `for` — finds
nothing; add a longer word. On PostgreSQL, a file name or an address inside a
text, `src/login.rs`, is one word: search for it as it is written.

### Wiki pages

A page is read, edited and deleted at `/repos/{owner}/{name}/wiki/{title}`, so
`POST /repos/{owner}/{name}/wiki` answers `400` for a title that is no part of an
address: an empty one, `.`, `..`, or one with `/`, a line break or another control
character. An import leaves such a page out and says so in the log. A page that got
such a title earlier has `"addressable": false` in the list
(`GET /repos/{owner}/{name}/wiki`) and is deleted with
`DELETE /repos/{owner}/{name}/wiki?title=…`.

A page has a `version`, which every edit raises. Send the one you read with the
`PATCH`: if somebody edited the page since, the answer is `409` and the page stays
as they left it. Without `version` the page is overwritten; what was there is in
its history either way.

### Writing and deleting a file

`POST` and `DELETE /repos/{owner}/{name}/contents/{path}` make one commit each.
What cannot be committed is refused with the reason:

- `400` for an empty commit message; for a path that ends in `/`, has an empty,
  `.` or `..` part, a name over 255 bytes or a name git reserves (`.git`); and
  for a path that is a folder or goes through a file;
- `409` when the file is no longer the one `sha` names, when a file created
  without a `sha` is already there, and when the edit changes nothing. The last
  includes a change that git does not store, such as the line ends of a file
  `.gitattributes` calls text.

`content` is the UTF-8 text git is to store, the same a read gives back. The line
ends and `$Id$` marks that `.gitattributes` asks for are applied to it;
`working-tree-encoding` is for a checkout and is not. The file keeps its mode. A
symbolic link can be deleted but not written over (`400`).

The commit goes to `branch`, the default branch when it is absent:

- a branch that does not exist is a `409` for a write and a `404` for a
  deletion, so a misspelt name creates nothing;
- a write creates its branch when `from` says what it starts from — a branch, a
  tag or a commit id. `sha` and "already there" are then judged by what the file
  is at `from`. `400` when `from` names nothing, `409` when `branch` exists
  already;
- a new branch is not named like a tag (`409`) or like a full commit id
  (`400`). `POST .../branches` holds to the same;
- the first commit of an empty repository needs no `from`.

Wherever a ref is read, a full commit id means the commit, even if there is a
branch of that name.

A path that `.gitignore` covers is written like any other: `.gitignore` is about
files nobody named. The path is a name and not a pattern.

### Repository overview (0.4.4)

Four read endpoints serve the repository home page. Each takes `?ref=` (a
branch, tag or commit; `HEAD` by default), needs read access to the
repository like `GET .../tree`, answers `400` for a malformed ref and `404` for
an unknown one, and is bounded: when it stops at its limit it says
`"complete": false` instead of reading the whole history or tree.

`GET /repos/{owner}/{name}/log?path=` is bounded the same way: changes of a path
are searched in the newest 100 000 commits, and `"complete": false` beside
`commits` says that older ones were not looked at. Without `path` it is always
`true`.

These answers are kept in memory by repository and commit, so asking again costs
no second walk; access is checked and the ref resolved on every request. Only so
many walks run at once (half of the processors, at least two), and one whose
client has disconnected stops.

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
usual authorization. An administrator can sign in through every door; anybody
else gets `503 MAINTENANCE_MODE`, or `sso_error=maintenance` from an identity
provider. A wrong password, first password or passkey gets the same `503` instead
of its usual `401`, so the answer does not confirm a guess. `POST /mcp` is served, and a
tool that writes answers with an error. Every other write still answers `503`.
What stays open, and how to end the mode without a session, is in
[Maintenance mode](install.md#maintenance-mode).

`GET /admin/users?q=` lists only the users whose username, display name or email
contains every word of `q`, whatever its case; `pagination.total` counts those.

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

The three lists have at most 200 entries each; a longer one is refused with
`400`. A longer list saved by an earlier version stays in force and is still
shown, and can be replaced by one that is no longer than itself.

Team membership creation now rejects a user who is not a current organization
member with `400`; removal from the organization deletes its team grants atomically.
Adding a user who is already a member of the organization or of the team, and
creating a team whose name the organization already uses, answer `409` and change
nothing. `PATCH /orgs/{name}/members/{user_id}` with `{"role": "owner" | "admin" |
"member"}` changes a role; `DELETE /orgs/{name}/membership` takes the caller out.
Both ask for the same recent sign-in as the other membership writes, and both
answer `409` when they would leave the organization without an owner.

Keys, webhooks, mirrors and bots go on working after the person who set them up has
lost their access. `left-access` lists what that would be, for every change that takes
access away:

| Asked before | `GET` |
| --- | --- |
| removing a collaborator, or lowering their permission | `/repos/{owner}/{name}/collaborators/{user_id}/left-access`, with `?permission=` for the latter |
| removing an organization member, or lowering their role | `/orgs/{name}/members/{user_id}/left-access`, with `?role=` for the latter |
| leaving an organization | `/orgs/{name}/membership/left-access` |
| removing a team member | `/orgs/{name}/teams/{team_id}/members/{user_id}/left-access` |
| deleting a team | `/orgs/{name}/teams/{team_id}/left-access`, with `left_by` naming whose each item is |
| transferring a repository | `/repos/{owner}/{name}/transfer/left-access?new_owner=`, with `left_by` as well |

`left` is what goes on working and gives more than the person still holds; it is empty
when the change takes nothing from them. `unattributed` is what has no recorded author,
and stays. Nothing is taken away unasked: `?revoke_left_access=true` on the matching
`DELETE` or `PATCH`, or on `POST /repos/{owner}/{name}/transfer`, makes the change and removes everything in `left` that is
`revocable`, in one transaction, and the answer lists it in `revoked`. Not `revocable`
are:

- a bot that is itself a member of the organization, unless its owner is removed from
  that organization. The bot has its access from its own membership; remove it from the
  organization to end it. `/repos/…/collaborators/…/left-access` names it to those who
  may see the members of the organization;
- for a person who leaves by themselves, what they could not have deleted before
  leaving. Their own bots and grants they may always take along. Owners and admins find
  the rest under `/orgs/{name}/members/{user_id}/left-access`, also afterwards.

A transfer takes access away from those who had it through the organization the
repository leaves, and from whoever gives away a repository of their own. A grant on the
repository itself moves with it, and what such a person set up is not in the list. The
list is for whoever may make the transfer; the webhooks of the organization stay with it.

The right to change a setting of a repository, a deploy key, a webhook or a mirror of it
included, to rename, transfer or delete it, to add, change or remove a collaborator, a
member or a team member, to create or delete a team, and to change or delete an
organization is asked for once more in the transaction that writes it. So is the right to
bring a repository into an organization, by creating, forking, transferring or importing
one, to give one a name that still leads to another, and to delete an issue or a pull
request. A request that was on its way when the right was taken away answers `403`; one
that was written first is in the list. An import that is refused then ends as failed, and
leaves no repository behind.

Two things that have begun are not cut short. A `git` transfer or a download that was
let in goes on to its end, and the next request is refused. A pass of a mirror that is
running when the mirror is removed may still finish; no other follows.

Any change that takes access away (those above, a deactivated or deleted account or
bot, a changed or deleted agent profile) also ends the agent runs that rested on it. If
one of them could not be ended with the change, the answer is `202` with
`agent_runs_stopping: true` beside its usual body: the change is made, and the run ends
within a minute. Webhooks and mirrors carry `created_by_id`, `null` when their author
is not known. The right to remove a member or change a role is decided when the change
is made: a role that changed while the request was on its way answers `403` or `409`.

`GET /orgs` lists the caller's organizations with `viewer_role` and
`viewer_can_create_repositories`, and `GET /orgs/{name}` answers a member the same
two; `POST /repos`, a fork, a transfer or an import into an organization where the
latter is `false` is refused with `403`. It is `true` for owners and admins, and
for members once an owner sends `{"members_can_create_repos": true}` to
`PATCH /orgs/{name}`. Only owners receive that field back; from anybody else a
patch that contains it is refused whole with `403`. A name that still redirects to
another repository is refused to a member with `403` even then.
