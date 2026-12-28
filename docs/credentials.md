# What each credential opens

Every way to authenticate to Plombir Git, against every kind of address it
serves. The table is read by a test (`credential_table_tests`) that sends one
real request per cell, so a number here is what the server answers.

## Credentials

| Column | What it is | How it is sent |
|---|---|---|
| none | Nothing at all | |
| cookie | A login session in the browser | `HttpOnly` cookie |
| session | The same login session in an API client | As the row says |
| repo | A personal access token with the `repo` scope | As the row says |
| user | A personal access token with the `user` scope | As the row says |
| admin | A personal access token with the `admin` scope, which includes the other two | As the row says |
| tools | A token confined to named MCP tools | As the row says |
| run | A token confined to MCP tools that may also use Git, as an agent run gets | As the row says |
| mfa | A sign-in that has passed the password and still owes the second factor | `HttpOnly` cookie |
| runner | The token a CI runner was registered with | As the row says |
| job | `CI_JOB_TOKEN` of a running job | As the row says |
| ssh-lfs | What `git-lfs-authenticate` hands out over SSH, here to a deploy key | `Authorization: SshLfsGrant …` |
| registry | What `/v2/auth/token` hands out to a container client | As the row says |
| metrics | `[observability].metrics_token`; without it `/metrics` is open to anyone | As the row says |

An account password is not a column: it is taken by the sign-in form, by
`/v2/auth/token` and over SSH, and by the last two only from an account without
a second factor. The table is about HTTP, so SSH keys are not in it: they open
Git over SSH, and `ssh-lfs` is what they get for Git LFS.

## Table

Every credential in the table belongs to the same person, or was issued for
that person's private repository. They own the repository and administer the
instance, so a refusal is about the credential and never about their rights.

`401` asks for a credential the address knows. `403` means the credential was
recognised and does not reach this far. `404` is a private repository answering
as if it did not exist. A row whose name ends in *recent login* takes a session
whose holder has just proved who they are; one signed in longer ago is answered
`403` with `sudo_required`.

| Door | Request | Sent as | none | cookie | session | repo | user | admin | tools | run | mfa | runner | job | ssh-lfs | registry | metrics |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Server, open | `GET /health` | Bearer | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 | 200 |
| Metrics | `GET /metrics` | Bearer | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 200 |
| API description | `GET /api-docs/openapi.json` | Bearer | 401 | 200 | 200 | 200 | 200 | 200 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Account area, open | `GET /api/v1/auth/sso/providers` | Bearer | 200 | 200 | 200 | 403 | 200 | 200 | 403 | 403 | 200 | 200 | 200 | 200 | 200 | 200 |
| Account area, open | `POST /api/v1/users/mfa/verify` | Bearer | 401 | 401 | 401 | 403 | 401 | 401 | 403 | 403 | 200 | 401 | 401 | 401 | 401 | 401 |
| Account area | `GET /api/v1/users/me` | Bearer | 401 | 200 | 200 | 403 | 200 | 200 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Account area, login session | `GET /api/v1/users/me/notification-settings` | Bearer | 401 | 200 | 200 | 403 | 403 | 403 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Account area, recent login | `POST /api/v1/users/tokens` | Bearer | 401 | 201 | 201 | 403 | 403 | 403 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Repository area, open | `GET /api/v1/repos/explore` | Bearer | 200 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 200 | 200 | 200 | 200 | 200 | 200 |
| Repository area | `GET /api/v1/repos/{owner}/{name}` | Bearer | 404 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 404 | 404 | 404 | 404 | 404 | 404 |
| Repository area | `POST /api/v1/repos/{owner}/{name}/labels` | Bearer | 404 | 201 | 201 | 201 | 403 | 201 | 403 | 403 | 404 | 404 | 404 | 404 | 404 | 404 |
| Repository area | `POST /api/v1/repos/{owner}/{name}/packages/{pkg_type}/publish` | Bearer | 404 | 201 | 201 | 201 | 403 | 201 | 403 | 403 | 404 | 404 | 404 | 404 | 404 | 404 |
| Repository area | `POST /api/v1/repos/{owner}/{name}/packages/nuget/publish` | X-NuGet-ApiKey | 401 | 201 | 201 | 201 | 403 | 201 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Repository area | `GET /api/v1/artifacts/{id}/download` | Bearer | 404 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 404 | 404 | 404 | 404 | 404 | 404 |
| Repository area, CI job may read | `GET /api/v1/repos/{owner}/{name}/packages/{pkg_type}/list` | Bearer | 404 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 404 | 404 | 200 | 404 | 404 | 404 |
| Repository area, CI job may read | `GET /api/v1/repos/{owner}/{name}/tree` | Bearer | 404 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 404 | 404 | 200 | 404 | 404 | 404 |
| Repository area, recent login | `POST /api/v1/repos/{owner}/{name}/keys` | Bearer | 404 | 201 | 201 | 403 | 403 | 403 | 403 | 403 | 404 | 404 | 404 | 404 | 404 | 404 |
| Administration | `GET /api/v1/admin/users` | Bearer | 401 | 200 | 200 | 403 | 403 | 200 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Administration, recent login | `POST /api/v1/runners/register` | Bearer | 401 | 201 | 201 | 403 | 403 | 403 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| MCP | `POST /api/v1/mcp` | Bearer | 401 | 401 | 200 | 200 | 403 | 200 | 200 | 200 | 401 | 401 | 401 | 401 | 401 | 401 |
| CI job identity | `GET /api/v1/ci/oidc/token` | Bearer | 401 | 401 | 401 | 401 | 403 | 401 | 403 | 403 | 401 | 401 | 200 | 401 | 401 | 401 |
| CI runner | `POST /api/v1/runners/{id}/heartbeat` | Bearer | 401 | 401 | 401 | 401 | 403 | 401 | 403 | 403 | 401 | 200 | 401 | 401 | 401 | 401 |
| Git LFS objects | `POST /api/v1/repos/{owner}/{name}/lfs/objects/batch` | Bearer | 401 | 200 | 200 | 200 | 403 | 200 | 403 | 200 | 401 | 404 | 404 | 200 | 404 | 404 |
| Git LFS locks | `GET /api/v1/repos/{owner}/{name}/lfs/locks` | Bearer | 401 | 200 | 200 | 200 | 403 | 200 | 403 | 403 | 401 | 404 | 404 | 200 | 404 | 404 |
| Git LFS locks | `POST /api/v1/repos/{owner}/{name}/lfs/locks` | Bearer | 401 | 201 | 201 | 201 | 403 | 201 | 403 | 403 | 401 | 404 | 404 | 403 | 404 | 404 |
| Git LFS locks | `POST /api/v1/repos/{owner}/{name}/lfs/locks/verify` | Bearer | 401 | 200 | 200 | 200 | 403 | 200 | 403 | 200 | 401 | 404 | 404 | 403 | 404 | 404 |
| Notification socket | `GET /api/v1/ws/notifications` | Bearer | 401 | 101 | 401 | 403 | 401 | 401 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Notification socket | `GET /api/v1/ws/notifications` | Subprotocol | 401 | 101 | 101 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 |
| Job log socket | `GET /api/v1/ws/job/{job_id}` | Bearer | 401 | 101 | 401 | 401 | 403 | 401 | 403 | 403 | 401 | 401 | 401 | 401 | 401 | 401 |
| Job log socket | `GET /api/v1/ws/job/{job_id}` | Subprotocol | 401 | 101 | 101 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 |
| Git | `GET /git/{owner}/{repo}/info/refs?service=git-upload-pack` | Basic | 401 | 401 | 200 | 200 | 403 | 200 | 403 | 200 | 401 | 401 | 401 | 401 | 401 | 401 |
| Git | `GET /git/{owner}/{repo}/info/refs?service=git-receive-pack` | Basic | 401 | 401 | 200 | 200 | 403 | 200 | 403 | 200 | 401 | 401 | 401 | 401 | 401 | 401 |
| Container registry, version check | `GET /v2/` | Bearer | 401 | 401 | 200 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 200 | 401 |
| Container registry | `GET /v2/{owner}/{repo}/tags/list` | Bearer | 401 | 401 | 200 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 200 | 401 |
| Container registry | `POST /v2/{owner}/{repo}/blobs/uploads/` | Bearer | 401 | 401 | 202 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 401 | 202 | 401 |
| Container registry, sign-in | `GET /v2/auth/token` | Basic | 200 | 200 | 401 | 200 | 401 | 200 | 401 | 401 | 200 | 401 | 401 | 200 | 401 | 401 |

`/v2/auth/token` answers a caller who shows nothing `200` as well: that token
is for nobody and pulls public images only.

## Narrower than a column

- Changing who may see a repository or an organization goes through the same
  address as renaming it, and asks for a recent login where the rest of the
  form does not.
- `run` reaches the Git LFS calls a clone and a push make, not the list of
  locks.
- A token may also be confined to repositories. It is then refused every other
  one, and `/v2/auth/token` refuses it altogether.
- A `CI_JOB_TOKEN` reads what `permissions:` of its job left it, and stops with
  the job ([CI](ci.md)).
- An agent's token and what it may do: [MCP](mcp.md) and [agents](agents.md).
- What a refusal looks like and what a dead credential is answered:
  [REST API](api.md).
